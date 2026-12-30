use super::*;
use quip_store::MailView;

const VIEW: MailView = MailView::running(PausedRootMail::Hold);

fn timer(f: &mut Fixture, lease: RunLease, seconds: u32) -> ToolInvocationId {
    tool_call(
        f,
        lease,
        "agent_wait",
        serde_json::json!(AgentWait::Timer {
            timeout_seconds: seconds
        }),
        EffectKind::ReadOnly,
    )
}

pub(super) fn arm(f: &mut Fixture, lease: RunLease, now: TimestampMs) -> ToolInvocationId {
    let wait = AgentWait::Timer { timeout_seconds: 1 };
    let call = timer(f, lease, 1);
    assert!(
        f.store
            .register_agent_wait(lease, call, &wait, now)
            .unwrap()
    );
    // Retrying the same invocation must not move the deadline.
    assert!(
        f.store
            .register_agent_wait(lease, call, &wait, now + 1)
            .unwrap()
    );
    settle_wait_call(f, lease, call);
    call
}

#[test]
fn timer_without_children_survives_restart_and_wakes_exactly_once() {
    let mut f = Fixture::new();
    let (root, branch) = (f.root, f.branch);
    let lease = f.run(root, branch);
    for timeout_seconds in [0, AgentWait::MAX_TIMEOUT_SECONDS + 1] {
        let invalid = AgentWait::Timer { timeout_seconds };
        let call = timer(&mut f, lease, timeout_seconds);
        assert!(matches!(
            f.store.register_agent_wait(lease, call, &invalid, 10),
            Err(StoreError::Invalid(_))
        ));
        settle_wait_call(&mut f, lease, call);
        assert_eq!(version(&f), 1);
    }
    let call = arm(&mut f, lease, 10);
    assert_eq!(version(&f), 22);
    run_state(&mut f, lease, RunState::Completed);
    f.reopen();
    assert_eq!(f.store.send_due_agent_notices(1009).unwrap(), Some(1010));
    assert!(!candidates(&f).contains(&root));
    assert_eq!(
        f.store.registered_agent_wait(lease, call).unwrap(),
        Some(true)
    );
    assert_eq!(f.store.send_due_agent_notices(1010).unwrap(), None);
    f.reopen();
    assert_eq!(f.store.send_due_agent_notices(5000).unwrap(), None);
    assert_eq!(
        f.store.registered_agent_wait(lease, call).unwrap(),
        Some(false)
    );
    assert!(candidates(&f).contains(&root));
    assert!(f.store.agent_wait_is_ready(root).unwrap());
    assert!(
        f.store
            .session_card(root)
            .unwrap()
            .background
            .standalone_timer
    );
    assert_eq!(
        f.store.list_activity().unwrap()[0].state,
        "Waiting on timer"
    );
    assert_eq!(f.store.mailbox_cursor(root).unwrap().accepted, 0);
    assert!(matches!(
        f.store
            .try_claim_answer_run(root, "fixture-qwen", PausedRootMail::Hold, 5001)
            .unwrap(),
        quip_store::AgentClaim::Idle
    ));
    let claim = f
        .store
        .claim_agent_turn(root, "fixture-qwen", 5002)
        .unwrap()
        .unwrap();
    let wait = AgentWait::Timer { timeout_seconds: 1 };
    assert_eq!(claim.trigger, AgentTurnTrigger::WaitResolved { wait });
    assert!(f.store.session_card(root).unwrap().background.is_empty());
    let rows = f.store.list_activity().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].run_id, Some(claim.run.id));
    assert!(claim.answer.is_none());
    assert_eq!(f.store.agent_wait(root).unwrap(), None);
    let inbox = f.store.read_agent_inbox(root, 0, 8).unwrap();
    assert_eq!(inbox.len(), 1);
    assert_eq!(
        inbox[0].context.as_ref().unwrap().event,
        Some(MailEvent::WaitTimedOut { wait })
    );
    assert_eq!(
        inbox[0].item.mail.body,
        format!("Your timer finished after 1 second. Timer id={call}. Continue the task.")
    );
    consume(&mut f, root, branch, claim.run.lease(), 1);
    run_state(&mut f, claim.run.lease(), RunState::Completed);
    f.store.settle_agent_turn(claim.run.id, 5003).unwrap();
    f.reopen();
    assert!(f.store.list_activity().unwrap().is_empty());
    assert_eq!(f.store.send_due_agent_notices(9999).unwrap(), None);
    assert!(!candidates(&f).contains(&root));
    assert_eq!(f.store.mailbox_cursor(root).unwrap().accepted, 1);
}

#[test]
fn only_an_idle_root_exposes_its_timer_and_a_stale_terminal_cannot_cancel_a_new_one() {
    let mut f = Fixture::new();
    let (root, branch) = (f.root, f.branch);
    let empty = f.store.mailbox_summary(root, VIEW, 1).unwrap();
    assert!(serde_json::to_value(&empty).unwrap().get("timer").is_none());
    assert!(!f.store.cancel_timer(root, ToolInvocationId::new()).unwrap());
    assert_eq!(version(&f), 1);

    let lease = f.run(root, branch);
    let first = arm(&mut f, lease, 10);
    assert_eq!(f.store.mailbox_summary(root, VIEW, 11).unwrap().timer, None);
    assert!(!f.store.cancel_timer(root, first).unwrap());
    run_state(&mut f, lease, RunState::Completed);

    let mut other = Store::open(&f.path).unwrap();
    assert_eq!(
        other.mailbox_summary(root, VIEW, 12).unwrap().timer,
        Some(first)
    );
    let lease = f.run(root, branch);
    let second = arm(&mut f, lease, 20);
    run_state(&mut f, lease, RunState::Completed);
    assert!(!other.cancel_timer(root, first).unwrap());
    assert_eq!(
        other.mailbox_summary(root, VIEW, 21).unwrap().timer,
        Some(second)
    );
    assert!(other.cancel_timer(root, second).unwrap());
    assert!(!other.cancel_timer(root, second).unwrap());
    f.reopen();
    assert_eq!(f.store.mailbox_summary(root, VIEW, 22).unwrap().timer, None);
    assert_eq!(f.store.send_due_agent_notices(2000).unwrap(), None);
    assert!(!candidates(&f).contains(&root));
    assert_eq!(f.store.mailbox_cursor(root).unwrap().accepted, 0);
}

#[test]
fn a_due_timer_is_cancellable_only_until_the_scheduler_claims_it() {
    for claimed in [false, true] {
        let mut f = Fixture::new();
        let root = f.root;
        let lease = f.run(root, f.branch);
        let call = arm(&mut f, lease, 10);
        run_state(&mut f, lease, RunState::Completed);
        f.store.send_due_agent_notices(1010).unwrap();
        let mut other = Store::open(&f.path).unwrap();
        assert_eq!(
            other.mailbox_summary(root, VIEW, 1011).unwrap().timer,
            Some(call)
        );
        if claimed {
            let wake = f
                .store
                .claim_agent_turn(root, "fixture-qwen", 1012)
                .unwrap()
                .unwrap();
            assert!(!other.cancel_timer(root, call).unwrap());
            assert_eq!(f.store.active_run(root).unwrap().unwrap().id, wake.run.id);
        } else {
            assert!(other.cancel_timer(root, call).unwrap());
            assert!(
                f.store
                    .claim_agent_turn(root, "fixture-qwen", 1012)
                    .unwrap()
                    .is_none()
            );
        }
        assert_eq!(other.mailbox_summary(root, VIEW, 1013).unwrap().timer, None);
        assert_eq!(
            f.store.mailbox_cursor(root).unwrap().accepted,
            u64::from(claimed)
        );
    }
}

#[test]
fn a_child_timer_cannot_be_cancelled_as_a_root_timer() {
    let mut f = Fixture::new();
    let child = f.spawn(f.root);
    let lease = f.run_agent(&child);
    let call = arm(&mut f, lease, 10);
    run_state(&mut f, lease, RunState::Completed);
    let running = f.store.get_agent(child.id).unwrap();
    f.operation(
        AgentActor::Controller,
        &change(&running, AgentState::Waiting),
    )
    .unwrap();
    for session in [f.root, child.id] {
        assert!(f.store.session_card(session).unwrap().background.is_empty());
        assert_eq!(
            f.store.mailbox_summary(session, VIEW, 11).unwrap().timer,
            None
        );
        assert!(!f.store.cancel_timer(session, call).unwrap());
    }
    assert_eq!(f.store.send_due_agent_notices(12).unwrap(), Some(1010));
}

#[test]
fn a_second_invocation_cannot_replace_a_live_timer() {
    let mut f = Fixture::new();
    let (root, branch) = (f.root, f.branch);
    let lease = f.run(root, branch);
    let first = arm(&mut f, lease, 10);
    let second = timer(&mut f, lease, 2);
    let wait = AgentWait::Timer { timeout_seconds: 2 };
    assert!(matches!(
        f.store.register_agent_wait(lease, second, &wait, 20),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(
        f.store.registered_agent_wait(lease, first).unwrap(),
        Some(true)
    );
    assert_eq!(f.store.registered_agent_wait(lease, second).unwrap(), None);
}

fn steer(f: &mut Fixture, lease: RunLease) {
    let (root, branch) = (f.root, f.branch);
    f.store
        .execute(
            &CommandRequest::new(Command::QueueInput {
                session_id: root,
                branch_id: branch,
                lease,
                input: QueuedInput {
                    id: NodeId::new(),
                    kind: QueuedInputKind::Steering,
                    text: "Change the check.".into(),
                    expanded: None,
                    attachments: Vec::new(),
                },
            }),
            11,
        )
        .unwrap();
    assert!(matches!(
        f.store.advance_input(lease, true, 12).unwrap(),
        InputAdvance::Appended
    ));
}

#[test]
fn a_retired_timer_keeps_its_receipt_until_the_call_settles() {
    let mut f = Fixture::new();
    let (root, branch) = (f.root, f.branch);
    let lease = f.run(root, branch);
    let first = timer(&mut f, lease, 1);
    let wait = AgentWait::Timer { timeout_seconds: 1 };
    assert!(
        f.store
            .register_agent_wait(lease, first, &wait, 10)
            .unwrap()
    );
    steer(&mut f, lease);
    assert_eq!(f.store.agent_wait(root).unwrap(), None);
    let second = timer(&mut f, lease, 1);
    assert!(matches!(
        f.store.register_agent_wait(lease, second, &wait, 13),
        Err(StoreError::Conflict(_))
    ));
    assert!(
        !f.store
            .register_agent_wait(lease, first, &wait, 14)
            .unwrap()
    );
    settle_wait_call(&mut f, lease, first);
    assert!(
        f.store
            .register_agent_wait(lease, second, &wait, 15)
            .unwrap()
    );
}

#[test]
fn steering_at_the_wait_boundary_cancels_only_that_timer() {
    let mut f = Fixture::new();
    let (root, branch) = (f.root, f.branch);
    let lease = f.run(root, branch);
    let call = arm(&mut f, lease, 10);
    steer(&mut f, lease);
    assert_eq!(f.store.agent_wait(root).unwrap(), None);
    assert_eq!(
        f.store.registered_agent_wait(lease, call).unwrap(),
        Some(false)
    );
    arm(&mut f, lease, 20);
    run_state(&mut f, lease, RunState::Completed);
    assert_eq!(f.store.send_due_agent_notices(1010).unwrap(), Some(1020));
    assert!(!candidates(&f).contains(&root));
    assert_eq!(f.store.send_due_agent_notices(1020).unwrap(), None);
    assert!(candidates(&f).contains(&root));
}

#[test]
fn fresh_user_turn_or_child_mail_wins_even_after_the_deadline() {
    for child_mail in [false, true] {
        for due in [false, true] {
            let mut f = Fixture::new();
            let (root, branch) = (f.root, f.branch);
            let lease = f.run(root, branch);
            arm(&mut f, lease, 10);
            run_state(&mut f, lease, RunState::Completed);
            if due {
                assert_eq!(f.store.send_due_agent_notices(1010).unwrap(), None);
            }
            if child_mail {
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
                let claim = f
                    .store
                    .claim_agent_turn(root, "fixture-qwen", 1020)
                    .unwrap()
                    .unwrap();
                assert!(matches!(claim.trigger, AgentTurnTrigger::Mailbox { .. }));
                consume(&mut f, root, branch, claim.run.lease(), 1);
                run_state(&mut f, claim.run.lease(), RunState::Completed);
                f.store.settle_agent_turn(claim.run.id, 1021).unwrap();
            } else {
                let user = f.run(root, branch);
                run_state(&mut f, user, RunState::Completed);
            }
            f.reopen();
            assert_eq!(f.store.send_due_agent_notices(9999).unwrap(), None);
            assert_eq!(f.store.agent_wait(root).unwrap(), None);
            assert_eq!(
                f.store.mailbox_cursor(root).unwrap().accepted,
                u64::from(child_mail)
            );
            assert!(!candidates(&f).contains(&root));
        }
    }
}

#[test]
fn stopping_before_the_wait_boundary_does_not_leave_a_wake() {
    for state in [RunState::Paused, RunState::Blocked, RunState::Cancelled] {
        let mut f = Fixture::new();
        let lease = f.run(f.root, f.branch);
        arm(&mut f, lease, 10);
        run_state(&mut f, lease, state);
        f.reopen();
        assert_eq!(f.store.send_due_agent_notices(1010).unwrap(), None);
        assert_eq!(f.store.agent_wait(f.root).unwrap(), None);
        assert!(!candidates(&f).contains(&f.root));
    }
}

#[test]
fn answer_turn_cannot_register_a_timer() {
    let mut f = Fixture::new();
    let root = f.root;
    child_awaiting_answer(&mut f);
    let quip_store::AgentClaim::Started(answer) = f
        .store
        .try_claim_answer_run(root, "fixture-qwen", PausedRootMail::Hold, 6)
        .unwrap()
    else {
        panic!("expected an answer turn");
    };
    let lease = answer.run.lease();
    let call = timer(&mut f, lease, 10);
    assert!(matches!(
        f.store.register_agent_wait(
            lease,
            call,
            &AgentWait::Timer {
                timeout_seconds: 10
            },
            11
        ),
        Err(StoreError::Invalid(_))
    ));
    assert_eq!(f.store.agent_wait(root).unwrap(), None);
    assert_eq!(version(&f), 16);
}

#[test]
fn switching_branches_cancels_a_root_timer_but_cannot_strand_a_child() {
    for delegated in [false, true] {
        let mut f = Fixture::new();
        let (session_id, lease) = if delegated {
            let child = f.spawn(f.root);
            let work = f
                .store
                .claim_agent_turn(child.id, "fixture-qwen", 2)
                .unwrap()
                .unwrap();
            (child.id, work.run.lease())
        } else {
            (f.root, f.run(f.root, f.branch))
        };
        arm(&mut f, lease, 10);
        run_state(&mut f, lease, RunState::Completed);
        if delegated {
            f.store.settle_agent_turn(lease.run_id, 11).unwrap();
        }
        let id = BranchId::new();
        f.store
            .execute(
                &CommandRequest::new(Command::ForkBranch {
                    session_id,
                    id,
                    from: None,
                }),
                12,
            )
            .unwrap();
        let expected_revision = f.store.get_session(session_id).unwrap().metadata_revision;
        let switch = CommandRequest::new(Command::SelectBranch {
            session_id,
            branch_id: id,
            expected_revision,
        });
        let result = f.store.execute(&switch, 13);
        if delegated {
            assert!(matches!(result, Err(StoreError::Busy(_))));
            assert_eq!(f.store.send_due_agent_notices(15).unwrap(), Some(1010));
        } else {
            result.unwrap();
            assert!(
                f.store
                    .session_card(session_id)
                    .unwrap()
                    .background
                    .is_empty()
            );
            assert!(f.store.list_activity().unwrap().is_empty());
            assert_eq!(f.store.send_due_agent_notices(15).unwrap(), None);
        }
        assert_eq!(f.store.agent_wait(session_id).unwrap().is_some(), delegated);
    }
}
