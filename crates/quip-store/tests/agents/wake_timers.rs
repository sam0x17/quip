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
    assert_eq!(same["next_at"], 1010);
    let (_, listed) = apply(&mut f, lease, WakeTimerAction::List, 510);
    assert_eq!(listed["timers"], json!(timers(&f)));
    assert_eq!(timers(&f)[0].invocation, first);
    let (second, updated) = apply(&mut f, lease, scheduled("build", false), 600);
    assert_eq!(updated["status"], "replaced");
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

#[test]
fn an_unresolved_wait_and_a_paused_turn_hold_the_wake_without_retiring_it() {
    let mut f = Fixture::new();
    let root = f.root;
    let lease = f.run(root, f.branch);
    let (id, _) = apply(&mut f, lease, scheduled("build", false), 10);
    let wait = timers::arm(&mut f, lease, 20);
    run_state(&mut f, lease, RunState::Completed);
    assert_eq!(f.store.send_due_agent_notices(1010).unwrap(), Some(1020));
    assert!(
        f.store
            .claim_agent_turn(root, "fixture-qwen", 1011)
            .unwrap()
            .is_none()
    );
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
    for number in 0..16 {
        apply(
            &mut f,
            lease,
            scheduled(&format!("build{number}"), true),
            10,
        );
    }
    let action = scheduled("another", false);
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
