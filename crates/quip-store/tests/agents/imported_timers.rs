use super::*;
use serde_json::json;

const PROMPT: &str = "Report on the new build.";
const PERIOD: TimestampMs = 300_000;

fn user_turn(f: &mut Fixture, session: SessionId, branch: BranchId, now: TimestampMs) -> RunLease {
    let turn = CommandRequest::new(Command::BeginTurn {
        id: RunId::new(),
        session_id: session,
        branch_id: branch,
        expected_revision: f.store.get_branch(branch).unwrap().context_revision,
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, "Check the build every five minutes."),
        from_queue: None,
        supersede: None,
    });
    let CommandResult::Run(run) = f.store.execute(&turn, now).unwrap().result else {
        panic!("expected a user turn");
    };
    run.lease()
}

fn schedule(f: &mut Fixture, lease: RunLease, now: TimestampMs) -> ToolInvocationId {
    let action = WakeTimerAction::Schedule {
        name: "build-watch".into(),
        prompt: PROMPT.into(),
        after_seconds: None,
        every_seconds: Some(300),
    };
    let id = tool_call(f, lease, "wake_timer", json!(action), EffectKind::Mutating);
    f.store.wake_timer(lease, id, action, now).unwrap();
    settle_wait_call(f, lease, id);
    id
}

fn copy_chat(f: &mut Fixture) -> Session {
    let mut source = Fixture::new();
    let (root, branch) = (source.root, source.branch);
    let lease = user_turn(&mut source, root, branch, 7);
    schedule(&mut source, lease, 10);
    run_state(&mut source, lease, RunState::Completed);
    let mut bytes = Vec::new();
    source
        .store
        .export_session_jsonl(root, &source.blobs, &mut bytes, 11)
        .unwrap();
    let export = quip_store::inspect_session_export(&bytes[..]).unwrap();
    let (chat, applied) = f
        .store
        .import_session_export(
            &bytes[..],
            &f.blobs,
            quip_store::SessionImportRequest {
                export: &export,
                cwd: "/tmp",
                environment: f.environment,
            },
            12,
        )
        .unwrap();
    assert!(applied);
    chat
}

#[test]
fn locally_armed_timers_each_wake_a_transferred_chat_without_replaying_history() {
    let mut f = Fixture::new();
    let chat = copy_chat(&mut f);
    let (root, branch) = (chat.id, chat.active_branch);
    // The source's schedule and prompts cannot start a run here.
    assert_eq!(f.store.send_due_agent_notices(PERIOD + 10).unwrap(), None);
    assert!(!candidates(&f).contains(&root));
    let bare = CommandRequest::new(Command::BeginRun {
        id: RunId::new(),
        session_id: root,
        branch_id: branch,
    });
    assert!(matches!(
        f.store.execute(&bare, PERIOD + 11),
        Err(StoreError::Conflict(_))
    ));

    let start = PERIOD + 20;
    let lease = user_turn(&mut f, root, branch, start);
    let recurring = schedule(&mut f, lease, start);
    let wait = AgentWait::Timer {
        timeout_seconds: 300,
    };
    let once = tool_call(
        &mut f,
        lease,
        "agent_wait",
        json!(wait),
        EffectKind::ReadOnly,
    );
    assert!(
        f.store
            .register_agent_wait(lease, once, &wait, start)
            .unwrap()
    );
    settle_wait(&mut f, lease, once);
    assert_eq!(
        f.store.send_due_agent_notices(start).unwrap(),
        Some(start + PERIOD)
    );

    // Both are overdue after thirteen minutes away. Missed repeats coalesce.
    let now = start + 780_000;
    f.reopen();
    assert_eq!(f.store.send_due_agent_notices(now).unwrap(), None);
    let mut expected = std::collections::HashSet::from([once, recurring]);
    let mut previous = lease.run_id;
    for sequence in 1..=2 {
        assert!(candidates(&f).contains(&root));
        let claim = f
            .store
            .claim_agent_turn(root, "fixture-qwen", now)
            .unwrap()
            .unwrap();
        assert_ne!(claim.run.id, previous);
        assert_eq!(claim.trigger, AgentTurnTrigger::WaitResolved { wait });
        previous = claim.run.id;
        let inbox = f.store.read_agent_inbox(root, sequence - 1, 2).unwrap();
        assert_eq!(inbox.len(), 1);
        let context = inbox[0].context.as_ref().unwrap();
        assert_eq!(context.origin, AgentMailOrigin::System);
        assert_eq!(context.event, Some(MailEvent::WaitTimedOut { wait }));
        let body = &inbox[0].item.mail.body;
        let id = if body.contains(PROMPT) {
            assert!(body.contains("build-watch"));
            recurring
        } else {
            assert!(body.contains("300 seconds"));
            once
        };
        assert!(body.contains(&format!("id={id}")));
        assert!(expected.remove(&id));
        consume(&mut f, root, branch, claim.run.lease(), sequence);
        run_state(&mut f, claim.run.lease(), RunState::Completed);
        f.store.settle_agent_turn(claim.run.id, now).unwrap();
        f.reopen();
    }
    assert!(expected.is_empty());
    assert_eq!(f.store.agent_wait(root).unwrap(), None);
    assert_eq!(
        f.store.send_due_agent_notices(now).unwrap(),
        Some(start + 3 * PERIOD)
    );
    assert!(!candidates(&f).contains(&root));
    assert_eq!(f.store.mailbox_cursor(root).unwrap().accepted, 2);
    f.store.check_consistency().unwrap();
}

#[test]
fn queued_mail_on_a_transfer_cannot_preempt_a_due_local_timer() {
    for named in [false, true] {
        let mut f = Fixture::new();
        let chat = copy_chat(&mut f);
        let (root, branch) = (chat.id, chat.active_branch);
        let lease = user_turn(&mut f, root, branch, 20);
        let id = if named {
            schedule(&mut f, lease, 20)
        } else {
            timers::arm(&mut f, lease, 20)
        };
        run_state(&mut f, lease, RunState::Completed);
        let request = ExternalMailRequest {
            session_id: root,
            sender: "tester".into(),
            message_id: uuid::Uuid::now_v7(),
            expects_reply: false,
            scheduled_wake: false,
            body: "Queued note.".into(),
        };
        let accepted = f.store.deliver_external(&request, &f.policy, 21).unwrap();
        assert!(matches!(accepted, ExternalMailOutcome::Accepted(receipt)
            if receipt.disposition == ExternalDisposition::Queued));
        assert!(matches!(
            f.store.try_claim_agent_turn(root, "fixture-qwen", 22),
            Err(StoreError::Conflict(_))
        ));
        let now = PERIOD + 20;
        f.store.send_due_agent_notices(now).unwrap();
        let claim = f
            .store
            .claim_agent_turn(root, "fixture-qwen", now)
            .unwrap()
            .unwrap();
        assert!(matches!(
            claim.trigger,
            AgentTurnTrigger::WaitResolved {
                wait: AgentWait::Timer { .. }
            }
        ));
        let inbox = f.store.read_agent_inbox(root, 0, 8).unwrap();
        assert_eq!(inbox.len(), 2);
        assert_eq!(
            inbox[0].context.as_ref().unwrap().origin,
            AgentMailOrigin::External
        );
        assert!(inbox[1].item.mail.body.contains(&format!("id={id}")));
        consume(&mut f, root, branch, claim.run.lease(), 2);
        run_state(&mut f, claim.run.lease(), RunState::Completed);
        f.store.settle_agent_turn(claim.run.id, now).unwrap();
        assert!(!candidates(&f).contains(&root));
        f.store.check_consistency().unwrap();
    }
}

#[test]
fn a_resolved_child_wait_cannot_starve_a_transferred_chats_timer() {
    let mut f = Fixture::new();
    let chat = copy_chat(&mut f);
    let (root, branch) = (chat.id, chat.active_branch);
    let lease = user_turn(&mut f, root, branch, 20);
    let timer = schedule(&mut f, lease, 20);
    let child = f.spawn(root);
    let wait = AgentWait::Child {
        agent_id: child.id,
        timeout_seconds: None,
    };
    let invocation = tool_call(
        &mut f,
        lease,
        "agent_wait",
        json!(wait),
        EffectKind::Mutating,
    );
    assert!(
        f.store
            .register_agent_wait(lease, invocation, &wait, 21)
            .unwrap()
    );
    settle_wait(&mut f, lease, invocation);

    let child_lease = f.run_agent(&child);
    run_state(&mut f, child_lease, RunState::Completed);
    let running = f.store.get_agent(child.id).unwrap();
    f.operation(
        AgentActor::Controller,
        &change(&running, AgentState::Complete),
    )
    .unwrap();
    // The report alone cannot restart imported history. Its wait must still
    // resolve when the next locally authorized timer starts a turn.
    assert!(matches!(
        f.store.try_claim_agent_turn(root, "fixture-qwen", 22),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(f.store.agent_wait(root).unwrap(), Some(wait));
    let now = PERIOD + 20;
    f.store.send_due_agent_notices(now).unwrap();
    let claim = f
        .store
        .claim_agent_turn(root, "fixture-qwen", now)
        .unwrap()
        .unwrap();
    assert_eq!(
        claim.trigger,
        AgentTurnTrigger::WaitResolved {
            wait: AgentWait::Timer {
                timeout_seconds: 300
            }
        }
    );
    assert_eq!(f.store.agent_wait(root).unwrap(), None);
    let inbox = f.store.read_agent_inbox(root, 0, 8).unwrap();
    assert_eq!(inbox.len(), 2);
    assert_eq!(inbox[0].item.mail.from, child.id);
    let notice = &inbox[1].item.mail.body;
    assert!(notice.contains(&format!("id={timer}")));
    assert!(!notice.contains("separate wait remains active"));
    consume(&mut f, root, branch, claim.run.lease(), 2);
    run_state(&mut f, claim.run.lease(), RunState::Completed);
    f.store.settle_agent_turn(claim.run.id, now).unwrap();
    assert!(!candidates(&f).contains(&root));
    f.store.check_consistency().unwrap();
}
