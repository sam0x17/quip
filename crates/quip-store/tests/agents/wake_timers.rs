use super::*;
use quip_store::{AgentClaim, MailView};
use serde_json::{Value, json};

const VIEW: MailView = MailView::running(PausedRootMail::Hold);

fn scheduled(name: &str, recurring: bool) -> WakeTimerAction {
    WakeTimerAction::Schedule {
        name: name.into(),
        prompt: "Check the build and report progress.".into(),
        after_seconds: (!recurring).then_some(1),
        every_seconds: recurring.then_some(1),
    }
}

fn start(f: &mut Fixture, lease: RunLease, action: &WakeTimerAction) -> ToolInvocationId {
    let mut arguments = json!(action);
    arguments
        .as_object_mut()
        .unwrap()
        .retain(|_, value| !value.is_null());
    tool_call(f, lease, "wake_timer", arguments, EffectKind::Mutating)
}

fn apply(
    f: &mut Fixture,
    lease: RunLease,
    action: WakeTimerAction,
    now: TimestampMs,
) -> (ToolInvocationId, Value) {
    let call = start(f, lease, &action);
    let receipt = f.store.wake_timer(lease, call, action, now).unwrap();
    settle_wait_call(f, lease, call);
    (call, receipt)
}

fn timers(f: &Fixture) -> Vec<WakeTimer> {
    f.store
        .mailbox_summary(f.root, VIEW, 0)
        .unwrap()
        .wake_timers
}

#[test]
fn status_tracks_named_wakes_without_counting_them_as_jobs() {
    let mut f = Fixture::new();
    let reader = Store::open(&f.path).unwrap();
    assert!(reader.list_activity().unwrap().is_empty());
    assert_eq!(version(&f), 1);
    let lease = f.run(f.root, f.branch);
    let (first, _) = apply(&mut f, lease, scheduled("private-name", false), 10);
    let (second, _) = apply(&mut f, lease, scheduled("private-name", true), 20);
    let (third, _) = apply(&mut f, lease, scheduled("another", false), 30);
    let rows = reader.list_activity().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].run_id, Some(lease.run_id));
    run_state(&mut f, lease, RunState::Completed);
    f.reopen();
    assert!(!f.store.cancel_wake_timer(f.root, first).unwrap());
    let rows = reader.list_activity().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, "Wake scheduled");
    assert_eq!(rows[0].started_at, None);
    assert_eq!(rows[0].run_id, None);
    let rendered = serde_json::to_string(&rows).unwrap();
    assert!(!rendered.contains("private-name"));
    assert!(!rendered.contains("Check the build"));
    assert!(!reader.has_running_jobs().unwrap());
    assert!(reader.session_card(f.root).unwrap().background.is_empty());
    assert_eq!(f.store.send_due_agent_notices(1020).unwrap(), Some(1030));
    // The two live timer indexes now both contain this root.
    let rows = reader.list_activity().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, "Wake due");
    assert!(f.store.cancel_wake_timer(f.root, second).unwrap());
    assert_eq!(reader.list_activity().unwrap()[0].state, "Wake scheduled");
    assert!(f.store.cancel_wake_timer(f.root, third).unwrap());
    assert!(reader.list_activity().unwrap().is_empty());
}

#[test]
fn a_scheduled_wake_does_not_displace_an_active_family_from_status() {
    let mut f = Fixture::new();
    let lease = f.run(f.root, f.branch);
    apply(&mut f, lease, scheduled("older", true), 10);
    run_state(&mut f, lease, RunState::Completed);
    let child = f.spawn(f.root);
    let newer = SessionId::new();
    let branch = BranchId::new();
    f.store
        .execute(
            &CommandRequest::new(Command::CreateSession {
                id: newer,
                branch_id: branch,
                parent_id: None,
                cwd: "/fixture".into(),
                name: "Active chat".into(),
                environment: None,
                tools: None,
            }),
            11,
        )
        .unwrap();
    f.run(newer, branch);
    let rows = f.store.list_activity().unwrap();
    assert_eq!(rows.len(), 3);
    let parent = rows.iter().position(|row| row.id == f.root).unwrap();
    assert_eq!(rows[parent + 1].id, child.id);
    assert_eq!(rows[parent].state, "Wake scheduled");
    let agent = f.run_agent(&child);
    run_state(&mut f, agent, RunState::Completed);
    let running = f.store.get_agent(child.id).unwrap();
    f.operation(
        AgentActor::Controller,
        &change(&running, AgentState::Complete),
    )
    .unwrap();
    let rows = f.store.list_activity().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].id, newer);
    assert_eq!(rows[1].id, f.root);
    assert_eq!(f.store.send_due_agent_notices(1010).unwrap(), None);
    let rows = f.store.list_activity().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].id, newer);
    assert_eq!(rows[1].id, f.root);
    assert_eq!(rows[1].state, "Wake due");
}

#[test]
fn status_recognizes_monitor_invocations_and_keeps_one_row_for_mixed_jobs() {
    use quip_store::{JobEnding, JobLimits};

    let status = |f: &Fixture| {
        let mut rows = f.store.list_activity().unwrap();
        assert_eq!(rows.len(), 1);
        assert!(!serde_json::to_string(&rows).unwrap().contains("private-"));
        rows.pop().unwrap().state
    };
    let end = |f: &mut Fixture, job: JobId| {
        let reason = "ended".into();
        f.store
            .end_job(job, &JobEnding::Lost { reason }, 20)
            .unwrap()
            .unwrap();
    };
    for stop_monitor_first in [true, false] {
        let mut f = Fixture::new();
        let lease = f.run(f.root, f.branch);
        let (timer, _) = apply(&mut f, lease, scheduled("private-name", true), 10);
        let mut detach = |arguments| {
            let tool = tool_call(&mut f, lease, "bash", arguments, EffectKind::Unknown);
            let mut job = jobs::job(&f, lease, tool);
            job.command = "Monitor · stream for 60s · private-label".into();
            assert!(f.store.record_job(&job, JobLimits::default(), 11).unwrap());
            settle_wait_call(&mut f, lease, tool);
            job.id
        };
        let regular = detach(json!({"command":"Monitor · stream for 60s · private-label"}));
        let monitor = detach(json!({"command":"private-command", "monitor":"private-label"}));
        run_state(&mut f, lease, RunState::Completed);
        f.reopen();
        assert_eq!(status(&f), "Monitor + bash");
        if stop_monitor_first {
            end(&mut f, monitor);
            assert_eq!(status(&f), "Running bash");
            end(&mut f, regular);
        } else {
            end(&mut f, regular);
            assert_eq!(status(&f), "Monitoring");
            end(&mut f, monitor);
        }
        assert_eq!(status(&f), "Wake scheduled");
        assert!(f.store.cancel_wake_timer(f.root, timer).unwrap());
        assert!(f.store.list_activity().unwrap().is_empty());
    }
}

const PREFIX: &str = "mcp__relay__";
const SCHEDULE: &str = "mcp__relay__gent_wake_schedule";
const UNSCHEDULE: &str = "mcp__relay__gent_wake_unschedule";

fn legacy_interval(name: &str) -> Value {
    json!({"name": name, "prompt": "Check progress.", "schedule": {"kind": "interval", "seconds": 840}})
}

fn legacy_call(f: &mut Fixture, lease: RunLease, tool: &str, arguments: Value) {
    let id = tool_call(f, lease, tool, arguments, EffectKind::Mutating);
    settle_wait_call(f, lease, id);
}

fn has_legacy(f: &Fixture) -> bool {
    f.store.has_legacy_gent_reminder(f.root, PREFIX).unwrap()
}

#[test]
fn legacy_reminder_evidence_requires_a_successful_interval_in_this_chat_and_server() {
    let mut f = Fixture::new();
    let lease = f.run(f.root, f.branch);
    for arguments in [
        legacy_interval(" "),
        json!({"name":"zero", "schedule":{"kind":"interval","seconds":0}}),
        json!({"name":"bad", "schedule":{"kind":"interval","seconds":"840"}}),
        json!({"name":"once", "schedule":{"kind":"once","seconds":840}}),
    ] {
        legacy_call(&mut f, lease, SCHEDULE, arguments);
    }
    let id = tool_call(
        &mut f,
        lease,
        SCHEDULE,
        legacy_interval("failed"),
        EffectKind::Mutating,
    );
    assert!(!has_legacy(&f));
    f.store
        .execute(
            &CommandRequest::new(Command::SettleTool {
                lease,
                id,
                outcome: ToolOutcome {
                    content: vec![ContentBlock::text("Rejected")],
                    is_error: true,
                    structured_content: Value::Null,
                },
            }),
            10,
        )
        .unwrap();
    assert!(!has_legacy(&f));
    legacy_call(&mut f, lease, SCHEDULE, legacy_interval("build"));
    run_state(&mut f, lease, RunState::Completed);
    f.reopen();
    assert!(has_legacy(&f));
    assert!(
        !f.store
            .has_legacy_gent_reminder(f.root, "mcp__other__")
            .unwrap()
    );
    assert!(
        !f.store
            .has_legacy_gent_reminder(SessionId::new(), PREFIX)
            .unwrap()
    );
    assert_eq!(version(&f), 1);
    assert!(timers(&f).is_empty());
    assert!(f.store.active_run(f.root).unwrap().is_none());
}

#[test]
fn legacy_reminder_offer_excludes_cancellations_replacements_and_native_timers() {
    let mut f = Fixture::new();
    let lease = f.run(f.root, f.branch);
    for (key, value) in [
        ("action", json!({"kind":"new_chat"})),
        ("prompt", json!("x".repeat(4097))),
        (
            "schedule",
            json!({"kind":"interval","seconds":4294967296_u64}),
        ),
    ] {
        let mut args = legacy_interval("unavailable");
        args[key] = value;
        legacy_call(&mut f, lease, SCHEDULE, args);
        assert!(!has_legacy(&f));
    }
    legacy_call(&mut f, lease, SCHEDULE, legacy_interval("build"));
    legacy_call(&mut f, lease, UNSCHEDULE, json!({"name":"build"}));
    assert!(!has_legacy(&f));
    legacy_call(&mut f, lease, SCHEDULE, legacy_interval("build"));
    assert!(has_legacy(&f));
    legacy_call(
        &mut f,
        lease,
        SCHEDULE,
        json!({"name":"build","schedule":{"kind":"once"}}),
    );
    assert!(!has_legacy(&f));
    legacy_call(&mut f, lease, SCHEDULE, legacy_interval("build"));
    apply(&mut f, lease, scheduled("build", true), 10);
    assert!(!has_legacy(&f));
    legacy_call(&mut f, lease, SCHEDULE, legacy_interval("second"));
    legacy_call(
        &mut f,
        lease,
        "mcp__other__gent_wake_unschedule",
        json!({"name":"second"}),
    );
    assert!(has_legacy(&f));
    legacy_call(&mut f, lease, UNSCHEDULE, json!({"name":"second"}));
    assert!(!has_legacy(&f));
    assert_eq!(timers(&f).len(), 1);
}

#[test]
fn scheduled_once_survives_restart_and_intervening_input_without_owning_a_run() {
    let mut f = Fixture::new();
    let (root, branch) = (f.root, f.branch);
    assert!(timers(&f).is_empty());
    assert!(
        !f.store
            .cancel_wake_timer(root, ToolInvocationId::new())
            .unwrap()
    );
    assert_eq!(version(&f), 1);
    let lease = f.run(root, branch);
    let (id, receipt) = apply(&mut f, lease, scheduled("build", false), 10);
    assert_eq!(version(&f), 24);
    assert_eq!(receipt["next_at"], 1010);
    assert_eq!(receipt["id"], json!(id));
    assert_eq!(timers(&f)[0].invocation, id);
    assert_eq!(f.store.agent_wait(root).unwrap(), None);
    run_state(&mut f, lease, RunState::Completed);
    f.reopen();
    assert!(f.store.active_run(root).unwrap().is_none());
    assert_eq!(f.store.send_due_agent_notices(1009).unwrap(), Some(1010));
    assert!(!candidates(&f).contains(&root));
    let message = f.run(root, branch);
    f.store
        .execute(
            &CommandRequest::new(Command::QueueInput {
                session_id: root,
                branch_id: branch,
                lease: message,
                input: QueuedInput {
                    id: NodeId::new(),
                    kind: QueuedInputKind::FollowUp,
                    text: "Check the tests too.".into(),
                    expanded: None,
                    attachments: vec![],
                },
            }),
            1009,
        )
        .unwrap();
    assert_eq!(f.store.send_due_agent_notices(1010).unwrap(), None);
    assert!(
        f.store
            .claim_agent_turn(root, "fixture-qwen", 1011)
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        f.store.advance_input(message, true, 1012).unwrap(),
        InputAdvance::Appended
    ));
    run_state(&mut f, message, RunState::Completed);
    f.reopen();
    assert_eq!(f.store.send_due_agent_notices(2000).unwrap(), None);
    assert!(candidates(&f).contains(&root));
    assert!(matches!(
        f.store
            .try_claim_answer_run(root, "fixture-qwen", PausedRootMail::Hold, 2000)
            .unwrap(),
        AgentClaim::Idle
    ));
    assert_eq!(f.store.mailbox_cursor(root).unwrap().accepted, 0);
    assert_eq!(timers(&f)[0].next_at, 1010);
    f.store.check_consistency().unwrap();

    let claim = f
        .store
        .claim_agent_turn(root, "fixture-qwen", 2001)
        .unwrap()
        .unwrap();
    assert_eq!(
        claim.trigger,
        AgentTurnTrigger::WaitResolved {
            wait: AgentWait::Timer { timeout_seconds: 1 }
        }
    );
    let mut other = Store::open(&f.path).unwrap();
    assert!(
        other
            .claim_agent_turn(root, "fixture-qwen", 2001)
            .unwrap()
            .is_none()
    );
    assert!(!other.cancel_wake_timer(root, id).unwrap());
    let inbox = f.store.read_agent_inbox(root, 0, 8).unwrap();
    assert_eq!(inbox.len(), 1);
    assert!(inbox[0].context.as_ref().unwrap().quiet);
    let body = &inbox[0].item.mail.body;
    assert!(body.contains("build") && body.contains("Check the build and report progress."));
    assert!(timers(&f).is_empty());
    consume(&mut f, root, branch, claim.run.lease(), 1);
    run_state(&mut f, claim.run.lease(), RunState::Completed);
    f.store.settle_agent_turn(claim.run.id, 2002).unwrap();
    assert_eq!(f.store.send_due_agent_notices(9999).unwrap(), None);
    assert!(!candidates(&f).contains(&root));
}

#[test]
fn a_claimed_wake_behind_a_full_page_of_quiet_copies_continues_only_its_own_run() {
    let mut f = Fixture::new();
    let (root, branch) = (f.root, f.branch);
    let child = f.spawn(root);
    let lease = f.run(root, branch);
    apply(&mut f, lease, scheduled("build", false), 10);
    let wait = timers::arm(&mut f, lease, 120);
    run_state(&mut f, lease, RunState::Completed);
    let copy = || send(root, child.id, MailKind::Update, None, "Review the build.");
    for _ in 0..64 {
        f.operation(AgentActor::User, &copy()).unwrap();
    }
    assert_eq!(f.store.send_due_agent_notices(1010).unwrap(), Some(1120));
    let claim = f
        .store
        .claim_agent_turn(root, "fixture-qwen", 1011)
        .unwrap()
        .unwrap();
    assert!(timers(&f).is_empty());
    let (_, pending) = f.store.pending_agent_context(root, 64).unwrap();
    assert_eq!(pending.len(), 64);
    assert!(
        pending
            .iter()
            .all(|i| i.quiet_status().is_some_and(MailEvent::quiet))
    );
    consume(&mut f, root, branch, claim.run.lease(), 64);
    assert!(matches!(
        f.store
            .advance_input(claim.run.lease(), true, 1012)
            .unwrap(),
        InputAdvance::Mail
    ));

    // Recovery keeps the original claim even though the timer is gone.
    f.reopen();
    f.store.recover_interrupted(1050).unwrap();
    let resumed = f
        .store
        .claim_agent_turn(root, "fixture-qwen", 1060)
        .unwrap()
        .unwrap();
    assert_eq!(resumed.run.id, claim.run.id);
    let lease = resumed.run.lease();
    let (_, pending) = f.store.pending_agent_context(root, 64).unwrap();
    assert_eq!(pending.len(), 1);
    assert!(matches!(
        pending[0].quiet_status(),
        Some(MailEvent::WaitTimedOut {
            wait: AgentWait::Timer { .. }
        })
    ));
    assert!(pending[0].item.mail.body.contains("Check the build"));
    assert!(matches!(
        f.store.advance_input(lease, true, 1061).unwrap(),
        InputAdvance::Mail
    ));
    consume(&mut f, root, branch, lease, 65);
    f.operation(AgentActor::User, &copy()).unwrap();
    assert!(matches!(
        f.store.advance_input(lease, true, 1062).unwrap(),
        InputAdvance::Finished(_)
    ));
    f.store.settle_agent_turn(lease.run_id, 1063).unwrap();
    assert!(!candidates(&f).contains(&root));
    assert!(f.store.cancel_timer(root, wait).unwrap());
}

#[test]
fn a_claimed_wake_does_not_override_a_user_pause() {
    let mut f = Fixture::new();
    let root = f.root;
    let lease = f.run(root, f.branch);
    apply(&mut f, lease, scheduled("build", false), 10);
    run_state(&mut f, lease, RunState::Completed);
    f.store.send_due_agent_notices(1010).unwrap();
    let claim = f
        .store
        .claim_agent_turn(root, "fixture-qwen", 1011)
        .unwrap()
        .unwrap();
    let lease = claim.run.lease();
    f.store
        .execute(
            &CommandRequest::new(Command::RequestRunPause { lease }),
            1012,
        )
        .unwrap();
    assert!(matches!(
        f.store.advance_input(lease, true, 1013).unwrap(),
        InputAdvance::Finished(run) if run.state == RunState::Paused
    ));
    f.store.settle_agent_turn(lease.run_id, 1014).unwrap();
    assert!(!candidates(&f).contains(&root));
    assert_eq!(f.store.mailbox_cursor(root).unwrap().consumed, 0);
}

#[test]
fn repeated_ticks_coalesce_and_keep_the_original_cadence_during_mail_and_recovery() {
    let mut f = Fixture::new();
    let (root, branch) = (f.root, f.branch);
    let lease = f.run(root, branch);
    let (id, _) = apply(&mut f, lease, scheduled("build", true), 10);
    run_state(&mut f, lease, RunState::Completed);
    assert_eq!(f.store.send_due_agent_notices(1010).unwrap(), None);
    let child = f.spawn(root);
    let actor = AgentActor::Session {
        id: child.id,
        lease: f.run_agent(&child),
    };
    f.operation(
        actor,
        &send(child.id, root, MailKind::Update, None, "Done."),
    )
    .unwrap();
    let mail = f
        .store
        .claim_agent_turn(root, "fixture-qwen", 1020)
        .unwrap()
        .unwrap();
    assert!(matches!(mail.trigger, AgentTurnTrigger::Mailbox { .. }));
    consume(&mut f, root, branch, mail.run.lease(), 1);
    run_state(&mut f, mail.run.lease(), RunState::Completed);
    f.store.settle_agent_turn(mail.run.id, 1021).unwrap();
    assert_eq!(timers(&f)[0].next_at, 1010);
    let wake = f
        .store
        .claim_agent_turn(root, "fixture-qwen", 8500)
        .unwrap()
        .unwrap();
    assert_eq!(timers(&f)[0].next_at, 9010);
    assert_eq!(f.store.send_due_agent_notices(8501).unwrap(), Some(9010));
    f.reopen();
    f.store.recover_interrupted(9000).unwrap();
    assert_eq!(f.store.send_due_agent_notices(9100).unwrap(), None);
    let recovered = f
        .store
        .claim_agent_turn(root, "fixture-qwen", 9101)
        .unwrap()
        .unwrap();
    assert_eq!(recovered.run.id, wake.run.id);
    assert_eq!(f.store.mailbox_cursor(root).unwrap().accepted, 2);
    assert_eq!(timers(&f)[0].next_at, 9010);
    consume(&mut f, root, branch, recovered.run.lease(), 2);
    run_state(&mut f, recovered.run.lease(), RunState::Completed);
    f.store.settle_agent_turn(wake.run.id, 9102).unwrap();
    let next = f
        .store
        .claim_agent_turn(root, "fixture-qwen", 15010)
        .unwrap()
        .unwrap();
    assert_ne!(next.run.id, wake.run.id);
    assert_eq!(f.store.mailbox_cursor(root).unwrap().accepted, 3);
    assert_eq!(timers(&f)[0].next_at, 16010);
    // The previous tick remains in history. Both notices identify the
    // same timer and distinguish their own original deadlines.
    let ticks = f.store.read_agent_inbox(root, 1, 8).unwrap();
    assert_eq!(ticks.len(), 2);
    for (tick, due) in ticks.iter().zip(["00:00:01", "00:00:09"]) {
        let text = &tick.item.mail.body;
        assert!(text.contains(&format!("id={id}")));
        assert!(text.contains(&format!("Due 1970-01-01 {due} UTC.")));
    }
    assert!(f.store.cancel_wake_timer(root, id).unwrap());
    assert_eq!(f.store.active_run(root).unwrap().unwrap().id, next.run.id);
    assert_eq!(f.store.send_due_agent_notices(16010).unwrap(), None);
}

#[test]
fn identical_settings_preserve_due_time_and_stale_cancellation_cannot_hit_a_replacement() {
    let mut f = Fixture::new();
    let lease = f.run(f.root, f.branch);
    let original = scheduled("build", true);
    let (first, _) = apply(&mut f, lease, original.clone(), 10);
    let (_, same) = apply(&mut f, lease, original, 500);
    assert_eq!(same["status"], "unchanged");
    assert_eq!(same["id"], json!(first));
    assert_eq!(same["next_at"], 1010);
    let (_, listed) = apply(&mut f, lease, WakeTimerAction::List, 510);
    assert_eq!(listed["timers"], json!(timers(&f)));
    assert_eq!(timers(&f)[0].invocation, first);
    let (second, updated) = apply(&mut f, lease, scheduled("build", false), 600);
    assert_eq!(updated["status"], "replaced");
    assert_eq!(updated["id"], json!(second));
    assert_eq!(timers(&f)[0].invocation, second);
    assert!(!f.store.cancel_wake_timer(f.root, first).unwrap());
    assert_eq!(f.store.send_due_agent_notices(1010).unwrap(), Some(1600));
    let cancel = WakeTimerAction::Cancel {
        name: "build".into(),
    };
    let (_, removed) = apply(&mut f, lease, cancel.clone(), 1600);
    assert_eq!(removed["cancelled"], true);
    let (_, already_gone) = apply(&mut f, lease, cancel, 1601);
    assert_eq!(already_gone["cancelled"], false);
    assert!(timers(&f).is_empty());
}

#[test]
fn recovery_settles_committed_and_uncommitted_calls_without_resurrecting_cancelled_work() {
    for committed in [false, true] {
        let mut f = Fixture::new();
        let lease = f.run(f.root, f.branch);
        let schedule = scheduled("test", true);
        let id = start(&mut f, lease, &schedule);
        let saved = committed.then(|| {
            let reply = f.store.wake_timer(lease, id, schedule.clone(), 10).unwrap();
            assert!(f.store.cancel_wake_timer(f.root, id).unwrap());
            assert_eq!(f.store.wake_timer(lease, id, schedule, 20).unwrap(), reply);
            reply
        });
        f.reopen();
        f.store.recover_interrupted(30).unwrap();
        let tool = f.store.get_tool(id).unwrap();
        assert_eq!(tool.state, ToolState::Settled);
        let outcome = tool.outcome.unwrap();
        assert_eq!(outcome.is_error, !committed);
        if let Some(reply) = saved {
            assert_eq!(outcome.structured_content, reply);
        } else {
            assert_eq!(version(&f), 1);
        }
        assert!(timers(&f).is_empty());
    }
}

#[test]
fn only_matching_started_root_calls_with_a_current_lease_can_schedule() {
    let mut f = Fixture::new();
    let lease = f.run(f.root, f.branch);
    let action = scheduled("build", true);
    let first = start(&mut f, lease, &action);
    let stale = RunLease {
        epoch: lease.epoch + 1,
        ..lease
    };
    assert!(f.store.wake_timer(stale, first, action.clone(), 1).is_err());
    assert!(
        f.store
            .wake_timer(lease, first, scheduled("other", true), 1)
            .is_err()
    );
    settle_wait_call(&mut f, lease, first);
    assert!(f.store.wake_timer(lease, first, action.clone(), 1).is_err());
    assert_eq!(version(&f), 1);
    run_state(&mut f, lease, RunState::Completed);
    let child = f.spawn(f.root);
    let child_lease = f.run_agent(&child);
    let call = start(&mut f, child_lease, &action);
    assert!(f.store.wake_timer(child_lease, call, action, 1).is_err());
    assert_eq!(version(&f), 16);
}

fn wait_for(f: &mut Fixture, lease: RunLease, wait: AgentWait) {
    let call = tool_call(f, lease, "agent_wait", json!(wait), EffectKind::Mutating);
    assert!(f.store.register_agent_wait(lease, call, &wait, 20).unwrap());
    settle_wait(f, lease, call);
}

#[test]
fn recurring_checks_survive_restart_during_a_child_wait_without_swallowing_its_result() {
    let mut f = Fixture::new();
    let (root, branch) = (f.root, f.branch);
    let child = f.spawn(root);
    let lease = f.run(root, branch);
    apply(&mut f, lease, scheduled("build", true), 10);
    let wait = AgentWait::Child {
        agent_id: child.id,
        timeout_seconds: None,
    };
    wait_for(&mut f, lease, wait);
    assert_eq!(f.store.send_due_agent_notices(1010).unwrap(), None);
    assert!(candidates(&f).contains(&root));
    let wake = f
        .store
        .claim_agent_turn(root, "fixture-qwen", 1010)
        .unwrap()
        .unwrap();
    assert_eq!(timers(&f)[0].next_at, 2010);
    assert_eq!(f.store.agent_wait(root).unwrap(), Some(wait));

    f.reopen();
    f.store.recover_interrupted(1100).unwrap();
    let resumed = f
        .store
        .claim_agent_turn(root, "fixture-qwen", 1101)
        .unwrap()
        .unwrap();
    assert_eq!(resumed.run.id, wake.run.id);
    assert_eq!(resumed.trigger, wake.trigger);
    assert_eq!(f.store.mailbox_cursor(root).unwrap().accepted, 1);
    let check = resumed.run.lease();
    consume(&mut f, root, branch, check, 1);
    // A model trying to renew a wait during the check must not replace it.
    let another = AgentWait::Timer {
        timeout_seconds: 60,
    };
    let call = tool_call(
        &mut f,
        check,
        "agent_wait",
        json!(another),
        EffectKind::Mutating,
    );
    assert!(matches!(
        f.store.register_agent_wait(check, call, &another, 1102),
        Err(StoreError::Conflict(_))
    ));
    settle_wait(&mut f, check, call);
    f.store.settle_agent_turn(resumed.run.id, 1103).unwrap();
    assert_eq!(f.store.agent_wait(root).unwrap(), Some(wait));
    assert!(!candidates(&f).contains(&root));

    // The child finishes as the next occurrence becomes due. Its report
    // wins this turn, then the timer runs once on the original cadence.
    let child_lease = f.run_agent(&child);
    run_state(&mut f, child_lease, RunState::Completed);
    let running = f.store.get_agent(child.id).unwrap();
    f.operation(
        AgentActor::Controller,
        &change(&running, AgentState::Complete),
    )
    .unwrap();
    assert_eq!(f.store.send_due_agent_notices(2010).unwrap(), None);
    let report = f
        .store
        .claim_agent_turn(root, "fixture-qwen", 2010)
        .unwrap()
        .unwrap();
    assert_eq!(report.trigger, AgentTurnTrigger::WaitResolved { wait });
    assert_eq!(f.store.agent_wait(root).unwrap(), None);
    assert_eq!(timers(&f)[0].next_at, 2010);
    consume(&mut f, root, branch, report.run.lease(), 2);
    run_state(&mut f, report.run.lease(), RunState::Completed);
    f.store.settle_agent_turn(report.run.id, 2011).unwrap();
    let next = f
        .store
        .claim_agent_turn(root, "fixture-qwen", 4200)
        .unwrap()
        .unwrap();
    assert_eq!(next.trigger, wake.trigger);
    assert_eq!(timers(&f)[0].next_at, 5010);
    assert_eq!(f.store.mailbox_cursor(root).unwrap().accepted, 3);
    f.store.check_consistency().unwrap();
}

#[test]
fn a_one_shot_check_preserves_an_unanswered_question_and_its_deadline() {
    let mut f = Fixture::new();
    let (root, branch) = (f.root, f.branch);
    let child = f.spawn(root);
    let lease = f.run(root, branch);
    apply(&mut f, lease, scheduled("build", false), 10);
    let question = accepted(
        f.operation(
            AgentActor::Session { id: root, lease },
            &send(root, child.id, MailKind::Question, None, "Which test?"),
        )
        .unwrap(),
    );
    let wait = AgentWait::Answer {
        correlation_id: question.context.id,
        timeout_seconds: Some(10),
    };
    wait_for(&mut f, lease, wait);
    f.reopen();
    assert_eq!(f.store.send_due_agent_notices(1010).unwrap(), Some(10020));
    let wake = f
        .store
        .claim_agent_turn(root, "fixture-qwen", 1010)
        .unwrap()
        .unwrap();
    assert!(timers(&f).is_empty());
    let inbox = f.store.read_agent_inbox(root, 0, 8).unwrap();
    assert_eq!(inbox.len(), 1);
    let body = &inbox[0].item.mail.body;
    assert!(body.contains("separate wait remains active"));
    consume(&mut f, root, branch, wake.run.lease(), 1);
    run_state(&mut f, wake.run.lease(), RunState::Completed);
    f.store.settle_agent_turn(wake.run.id, 1100).unwrap();
    assert_eq!(f.store.agent_wait(root).unwrap(), Some(wait));
    assert_eq!(f.store.send_due_agent_notices(1101).unwrap(), Some(10020));
    assert!(!candidates(&f).contains(&root));

    let lease = f.run_agent(&child);
    consume(
        &mut f,
        child.id,
        child.branch_id,
        lease,
        question.item.sequence,
    );
    f.operation(
        AgentActor::Session {
            id: child.id,
            lease,
        },
        &send(
            child.id,
            root,
            MailKind::Answer,
            Some(question.context.id),
            "Build.",
        ),
    )
    .unwrap();
    let reply = f
        .store
        .claim_agent_turn(root, "fixture-qwen", 1102)
        .unwrap()
        .unwrap();
    assert_eq!(reply.trigger, AgentTurnTrigger::WaitResolved { wait });
    consume(&mut f, root, branch, reply.run.lease(), 2);
    run_state(&mut f, reply.run.lease(), RunState::Completed);
    f.store.settle_agent_turn(reply.run.id, 1103).unwrap();
    assert_eq!(f.store.send_due_agent_notices(10020).unwrap(), None);
    assert_eq!(f.store.mailbox_cursor(root).unwrap().accepted, 2);
    assert!(!candidates(&f).contains(&root));
}

#[test]
fn two_named_wakes_and_a_separate_wait_each_start_one_turn_across_restart() {
    let mut f = Fixture::new();
    let (root, branch) = (f.root, f.branch);
    let lease = f.run(root, branch);
    let (repeating, _) = apply(&mut f, lease, scheduled("build", true), 10);
    let (once, _) = apply(&mut f, lease, scheduled("deploy", false), 10);
    let wait = timers::arm(&mut f, lease, 20);
    run_state(&mut f, lease, RunState::Completed);
    assert_eq!(f.store.send_due_agent_notices(1010).unwrap(), Some(1020));

    // Claim one tick, then restart while it is running. Its notice must
    // survive without consuming the other wake or changing the wait.
    let first = f
        .store
        .claim_agent_turn(root, "fixture-qwen", 1010)
        .unwrap()
        .unwrap();
    f.reopen();
    f.store.recover_interrupted(1011).unwrap();
    for (sequence, name, id) in [(1, "build", repeating), (2, "deploy", once)] {
        let claim = f
            .store
            .claim_agent_turn(root, "fixture-qwen", 1012 + sequence)
            .unwrap()
            .unwrap();
        assert_eq!(claim.run.id == first.run.id, sequence == 1);
        assert_eq!(f.store.mailbox_cursor(root).unwrap().accepted, sequence);
        let inbox = f.store.read_agent_inbox(root, sequence - 1, 8).unwrap();
        assert_eq!(inbox.len(), 1);
        let body = &inbox[0].item.mail.body;
        assert!(body.contains(&format!("Scheduled wake {name}")));
        assert!(body.contains(&format!("id={id}")));
        assert!(body.contains("Check the build and report progress."));
        assert!(body.contains("separate wait remains active"));
        consume(&mut f, root, branch, claim.run.lease(), sequence);
        run_state(&mut f, claim.run.lease(), RunState::Completed);
        f.store
            .settle_agent_turn(claim.run.id, 1015 + sequence)
            .unwrap();
        assert_eq!(
            f.store.registered_agent_wait(lease, wait).unwrap(),
            Some(true)
        );
    }
    assert_eq!(timers(&f).len(), 1);
    assert_eq!(timers(&f)[0].invocation, repeating);
    assert_eq!(timers(&f)[0].next_at, 2010);
    assert_eq!(f.store.send_due_agent_notices(1019).unwrap(), Some(1020));
    assert!(!candidates(&f).contains(&root));
    assert_eq!(f.store.send_due_agent_notices(1020).unwrap(), Some(2010));
    let last = f
        .store
        .claim_agent_turn(root, "fixture-qwen", 1020)
        .unwrap()
        .unwrap();
    let inbox = f.store.read_agent_inbox(root, 2, 8).unwrap();
    assert_eq!(inbox.len(), 1);
    assert!(inbox[0].item.mail.body.contains(&format!("id={wait}")));
    consume(&mut f, root, branch, last.run.lease(), 3);
    run_state(&mut f, last.run.lease(), RunState::Completed);
    f.store.settle_agent_turn(last.run.id, 1021).unwrap();
    assert!(!candidates(&f).contains(&root));
    assert_eq!(f.store.mailbox_cursor(root).unwrap().accepted, 3);
    f.store.check_consistency().unwrap();
}

#[test]
fn cancelling_a_wait_and_pausing_a_turn_leave_the_named_wake_intact() {
    let mut f = Fixture::new();
    let root = f.root;
    let lease = f.run(root, f.branch);
    let (id, _) = apply(&mut f, lease, scheduled("build", false), 10);
    let wait = timers::arm(&mut f, lease, 20);
    run_state(&mut f, lease, RunState::Completed);
    assert_eq!(f.store.send_due_agent_notices(1010).unwrap(), Some(1020));
    assert!(f.store.cancel_timer(root, wait).unwrap());
    assert!(candidates(&f).contains(&root));
    let user = f.run(root, f.branch);
    run_state(&mut f, user, RunState::Paused);
    assert!(!candidates(&f).contains(&root));
    assert!(
        f.store
            .claim_agent_turn(root, "fixture-qwen", 2000)
            .unwrap()
            .is_none()
    );
    assert_eq!(timers(&f)[0].invocation, id);
    assert!(f.store.cancel_wake_timer(root, id).unwrap());
    assert_eq!(f.store.mailbox_cursor(root).unwrap().accepted, 0);
}

#[test]
fn switching_branch_holds_the_wake_and_deleting_the_chat_clears_all_branches() {
    let mut f = Fixture::new();
    let (root, branch) = (f.root, f.branch);
    let lease = f.run(root, branch);
    let (id, _) = apply(&mut f, lease, scheduled("build", true), 10);
    run_state(&mut f, lease, RunState::Completed);
    let other = BranchId::new();
    f.store
        .execute(
            &CommandRequest::new(Command::ForkBranch {
                session_id: root,
                id: other,
                from: None,
            }),
            20,
        )
        .unwrap();
    for target in [other, branch, other] {
        let expected_revision = f.store.get_session(root).unwrap().metadata_revision;
        f.store
            .execute(
                &CommandRequest::new(Command::SelectBranch {
                    session_id: root,
                    branch_id: target,
                    expected_revision,
                }),
                30,
            )
            .unwrap();
        f.store.send_due_agent_notices(1010).unwrap();
        assert_eq!(candidates(&f).contains(&root), target == branch);
        assert_eq!(f.store.list_activity().unwrap().is_empty(), target == other);
        if target == other {
            assert!(timers(&f).is_empty());
            assert!(!f.store.cancel_wake_timer(root, id).unwrap());
            assert!(
                f.store
                    .claim_agent_turn(root, "fixture-qwen", 1011)
                    .unwrap()
                    .is_none()
            );
        }
    }
    let expected_revision = f.store.get_session(root).unwrap().metadata_revision;
    f.store
        .execute(
            &CommandRequest::new(Command::ArchiveSession {
                session_id: root,
                expected_revision,
            }),
            2000,
        )
        .unwrap();
    f.store.check_consistency().unwrap();
    assert_eq!(f.store.send_due_agent_notices(3000).unwrap(), None);
    assert!(!candidates(&f).contains(&root));
}

#[test]
fn only_sixteen_timers_may_be_active_but_existing_names_can_be_replaced() {
    let mut f = Fixture::new();
    let lease = f.run(f.root, f.branch);
    legacy_call(&mut f, lease, SCHEDULE, legacy_interval("monitor"));
    assert!(has_legacy(&f));
    for number in 0..16 {
        apply(
            &mut f,
            lease,
            scheduled(&format!("build{number}"), true),
            10,
        );
    }
    let action = scheduled("another", false);
    assert!(!has_legacy(&f));
    let id = start(&mut f, lease, &action);
    assert!(matches!(
        f.store.wake_timer(lease, id, action, 15),
        Err(StoreError::Invalid(_))
    ));
    settle_wait_call(&mut f, lease, id);
    apply(&mut f, lease, scheduled("build0", false), 20);
    assert_eq!(timers(&f).len(), 16);
    f.store.check_consistency().unwrap();
}

#[test]
fn scheduled_prompts_neither_wake_goals_nor_register_in_answer_turns() {
    let mut f = Fixture::new();
    let root = f.root;
    let lease = f.run(root, f.branch);
    let (id, _) = apply(&mut f, lease, scheduled("build", false), 10);
    run_state(&mut f, lease, RunState::Completed);
    let state = f
        .blobs
        .put(b"{}".as_slice(), GOAL_STATE_MEDIA_TYPE, 2)
        .unwrap();
    f.store
        .execute_goal_operation(&f.blobs, CommandId::new(), &"create", 20, |tx| {
            tx.create_goal(
                GoalId::new(),
                root,
                GoalSlot::Active,
                GoalCheckpoint {
                    controller_revision: 1,
                    status: GoalStatusKind::Running,
                    wake_at: Some(2000),
                    attempt: None,
                    state,
                },
            )?;
            Ok(())
        })
        .unwrap();
    assert_eq!(f.store.send_due_agent_notices(1010).unwrap(), None);
    assert!(!candidates(&f).contains(&root));
    assert!(
        f.store
            .claim_agent_turn(root, "fixture-qwen", 1010)
            .unwrap()
            .is_none()
    );
    assert!(f.store.cancel_wake_timer(root, id).unwrap());

    let mut f = Fixture::new();
    let root = f.root;
    child_awaiting_answer(&mut f);
    let AgentClaim::Started(answer) = f
        .store
        .try_claim_answer_run(root, "fixture-qwen", PausedRootMail::Hold, 6)
        .unwrap()
    else {
        panic!("expected an answer turn");
    };
    let lease = answer.run.lease();
    let action = scheduled("build", true);
    let call = start(&mut f, lease, &action);
    assert!(matches!(
        f.store.wake_timer(lease, call, action, 15),
        Err(StoreError::Invalid(_))
    ));
    assert!(timers(&f).is_empty());
    assert_eq!(version(&f), 16);
}

#[test]
fn an_ephemeral_store_never_registers_persistent_timers() {
    let mut f = Fixture::new();
    f.store = Store::in_memory().unwrap();
    f.store
        .execute(
            &CommandRequest::new(Command::CreateSession {
                id: f.root,
                branch_id: f.branch,
                parent_id: None,
                cwd: "/fixture".into(),
                name: "Private chat".into(),
                environment: None,
                tools: None,
            }),
            1,
        )
        .unwrap();
    let lease = f.run(f.root, f.branch);
    let action = scheduled("build", true);
    let call = start(&mut f, lease, &action);
    assert!(matches!(
        f.store.wake_timer(lease, call, action, 10),
        Err(StoreError::Invalid(_))
    ));
    assert!(timers(&f).is_empty());
}

#[test]
fn a_childs_quiet_reminder_during_a_scheduled_check_preserves_the_delay() {
    let mut f = Fixture::new();
    let (root, branch) = (f.root, f.branch);
    let (child, question) = child_awaiting_answer(&mut f);
    let lease = f.run(root, branch);
    consume_question(&mut f, lease, question.item.sequence);
    apply(&mut f, lease, scheduled("build", false), 299_002);
    let wait = timers::arm(&mut f, lease, 299_100);
    run_state(&mut f, lease, RunState::Completed);

    f.store.send_due_agent_notices(300_002).unwrap();
    let claim = f
        .store
        .claim_agent_turn(root, "fixture-qwen", 300_002)
        .unwrap()
        .unwrap();
    let inbox = f
        .store
        .read_agent_inbox(root, question.item.sequence, 8)
        .unwrap();
    assert_eq!(inbox.len(), 2);
    assert_eq!(inbox[0].item.mail.from, child.id);
    let reminder = inbox[0].context.as_ref().unwrap();
    assert!(reminder.quiet);
    assert!(matches!(reminder.event, Some(MailEvent::Reminder { .. })));
    assert!(inbox[1].item.mail.body.contains("Scheduled wake build"));
    consume(
        &mut f,
        root,
        branch,
        claim.run.lease(),
        inbox[1].item.sequence,
    );
    run_state(&mut f, claim.run.lease(), RunState::Completed);
    f.store.settle_agent_turn(claim.run.id, 300_003).unwrap();
    assert!(f.store.cancel_timer(root, wait).unwrap());
}

#[test]
fn a_full_quiet_mailbox_keeps_room_for_the_claimed_timer_id() {
    for named in [false, true] {
        let mut f = Fixture::new();
        let (root, branch) = (f.root, f.branch);
        let children = [f.spawn(root), f.spawn(root)];
        let lease = f.run(root, branch);
        let id = if named {
            apply(&mut f, lease, scheduled("build", false), 10).0
        } else {
            timers::arm(&mut f, lease, 10)
        };
        run_state(&mut f, lease, RunState::Completed);
        let capacity = usize::from(f.policy.max_pending_mail.get())
            + usize::from(quip_store::MailLimits::default().system_headroom);
        // The last copy does not fit. Each recipient still has room.
        for i in 0..=capacity {
            let copy = send(
                root,
                children[i % 2].id,
                MailKind::Update,
                None,
                "Check the build.",
            );
            f.operation(AgentActor::User, &copy).unwrap();
        }
        let full = capacity as u64;
        assert_eq!(f.store.mailbox_cursor(root).unwrap().accepted, full);
        f.store.send_due_agent_notices(1010).unwrap();
        let claim = f
            .store
            .claim_agent_turn(root, "fixture-qwen", 1011)
            .unwrap()
            .unwrap();
        let inbox = f.store.read_agent_inbox(root, full, 8).unwrap();
        assert_eq!(inbox.len(), 1);
        assert!(inbox[0].item.mail.body.contains(&format!("id={id}")));
        let lease = claim.run.lease();
        for through in (64..=full).step_by(64) {
            consume(&mut f, root, branch, lease, through);
            assert!(matches!(
                f.store.advance_input(lease, true, 1012).unwrap(),
                InputAdvance::Mail
            ));
        }
        consume(&mut f, root, branch, lease, full + 1);
        run_state(&mut f, lease, RunState::Completed);
        f.store.settle_agent_turn(claim.run.id, 1013).unwrap();
        assert!(!candidates(&f).contains(&root));
    }
}
