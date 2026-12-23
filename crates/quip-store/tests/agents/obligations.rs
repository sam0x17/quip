//! Obligations: implicit answers, duplicate answers, direct edges, cycle
//! notices, reminders and wait timeouts.

use super::*;

/// A running child and its executor's actor.
fn running_child(fixture: &mut Fixture, parent: SessionId) -> (AgentRecord, AgentActor) {
    let child = fixture.spawn(parent);
    let lease = fixture.run_agent(&child);
    (
        child.clone(),
        AgentActor::Session {
            id: child.id,
            lease,
        },
    )
}

fn ask(fixture: &mut Fixture, actor: AgentActor, from: SessionId, to: SessionId) -> MailId {
    accepted(
        fixture
            .operation(
                actor,
                &send(from, to, MailKind::Question, None, "Which file?"),
            )
            .unwrap(),
    )
    .context
    .id
}

fn refusal(error: StoreError) -> String {
    match error {
        StoreError::Invalid(text) | StoreError::Conflict(text) | StoreError::Busy(text) => text,
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn answer_without_reply_to_binds_to_the_single_open_question() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, actor) = running_child(&mut fixture, root);
    let question = ask(&mut fixture, actor, child.id, root);

    // With only the recipient named, the answer binds to its open question,
    // and a retry of the same request replays the bound answer.
    let request = send(root, child.id, MailKind::Answer, None, "Open fixture.txt.");
    let answer = accepted(fixture.operation(AgentActor::User, &request).unwrap());
    assert_eq!(answer.item.mail.reply_to, Some(question));
    assert_eq!(answer.context.correlation_id, question);
    let replay = fixture.operation(AgentActor::User, &request).unwrap();
    assert_eq!(replay.disposition, CommandDisposition::Replayed);
    assert_eq!(accepted(replay), answer);
    // The same mail under a new command is the same message.
    let AgentCommand::SendMail(mail) = &request.command else {
        unreachable!()
    };
    let again = AgentRequest {
        id: CommandId::new(),
        command: AgentCommand::SendMail(mail.clone()),
    };
    assert_eq!(
        accepted(fixture.operation(AgentActor::User, &again).unwrap())
            .item
            .mail
            .reply_to,
        Some(question)
    );

    // With neither field, the store names where the only open question came
    // from; a retry of that answer gets the same binding after it was sent.
    let second = ask(&mut fixture, actor, child.id, root);
    let id = MailId::new();
    assert_eq!(
        fixture.store.implicit_answer(root, id).unwrap(),
        (child.id, second)
    );
    let mut request = send(root, child.id, MailKind::Answer, Some(second), "Yes.");
    let AgentCommand::SendMail(mail) = &mut request.command else {
        unreachable!()
    };
    mail.id = id;
    fixture.operation(AgentActor::User, &request).unwrap();
    assert_eq!(
        fixture.store.implicit_answer(root, id).unwrap(),
        (child.id, second)
    );

    // No open question, or more than one, is refused with the open IDs.
    let text = refusal(
        fixture
            .operation(
                AgentActor::User,
                &send(root, child.id, MailKind::Answer, None, "Nothing."),
            )
            .unwrap_err(),
    );
    assert!(text.starts_with("Not sent:"), "{text}");
    assert!(text.contains("no open question"), "{text}");
    let first = ask(&mut fixture, actor, child.id, root);
    let other = ask(&mut fixture, actor, child.id, root);
    let text = refusal(
        fixture
            .operation(
                AgentActor::User,
                &send(root, child.id, MailKind::Answer, None, "Which?"),
            )
            .unwrap_err(),
    );
    assert!(
        text.contains(&format!("Open questions: {first}, {other}.")),
        "{text}"
    );
    let text = refusal(
        fixture
            .store
            .implicit_answer(root, MailId::new())
            .unwrap_err(),
    );
    assert!(
        text.contains(&format!("Open questions: {first}, {other}.")),
        "{text}"
    );
}

#[test]
fn second_answer_is_refused_with_the_first() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, actor) = running_child(&mut fixture, root);
    let question = ask(&mut fixture, actor, child.id, root);
    fixture
        .operation(
            AgentActor::User,
            &send(
                root,
                child.id,
                MailKind::Answer,
                Some(question),
                "Use the fixture in the tests directory.",
            ),
        )
        .unwrap();
    let text = refusal(
        fixture
            .operation(
                AgentActor::User,
                &send(root, child.id, MailKind::Answer, Some(question), "Or not."),
            )
            .unwrap_err(),
    );
    let short = short_id(question);
    assert_eq!(
        text,
        format!(
            "Not sent: {short} was already answered by the user acting as you just now: 'Use the fixture in the tests directory.'. Send an update with reply_to to add to it."
        )
    );
    // An update that replies to the question adds to the answer.
    fixture
        .operation(
            AgentActor::User,
            &send(root, child.id, MailKind::Update, Some(question), "Or not."),
        )
        .unwrap();
}

#[test]
fn mail_stays_on_direct_edges() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, _) = running_child(&mut fixture, root);
    let (grandchild, actor) = running_child(&mut fixture, child.id);
    for (actor, from, to) in [
        (actor, grandchild.id, root),
        (AgentActor::User, root, grandchild.id),
    ] {
        let text = refusal(
            fixture
                .operation(actor, &send(from, to, MailKind::Question, None, "Hi?"))
                .unwrap_err(),
        );
        assert!(
            text.ends_with("is not your parent or direct child. Mail goes one level at a time."),
            "{text}"
        );
    }
    // Each hop is allowed.
    ask(&mut fixture, actor, grandchild.id, child.id);
}

#[test]
fn envelopes_list_what_each_side_owes_and_awaits() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, question) = child_awaiting_answer(&mut fixture);
    let items = fixture.store.read_agent_inbox(root, 0, 8).unwrap();
    let envelope = fixture
        .store
        .mail_envelope(root, &items, 60_002)
        .unwrap()
        .unwrap();
    assert_eq!(envelope.format, 3);
    assert_eq!(envelope.staged_at, 60_002);
    assert_eq!(
        envelope.owed,
        vec![MailObligation {
            question: question.context.id,
            peer: child.id,
            asked_at: Some(2),
            waiting: true,
        }]
    );
    assert!(envelope.awaited.is_empty());
    assert!(envelope.answered.is_empty());
    assert_eq!(
        envelope.accepted,
        vec![MailTime {
            mail: question.context.id,
            at: 2,
            clock: None,
        }]
    );
    let party = |id| {
        envelope
            .parties
            .iter()
            .find(|party| party.id == id)
            .unwrap()
            .clone()
    };
    assert_eq!(party(root).relation, MailRelation::Own);
    assert_eq!(party(child.id).relation, MailRelation::Child);
    assert_eq!(party(child.id).name, "Research child");

    // The asker sees the question it awaits; once answered, the batch that
    // holds it says so.
    let child_view = fixture
        .store
        .mail_envelope(child.id, &items, 60_002)
        .unwrap()
        .unwrap();
    assert_eq!(child_view.awaited.len(), 1);
    assert_eq!(child_view.awaited[0].peer, root);
    assert_eq!(
        fixture
            .store
            .mail_envelope(child.id, &items, 60_002)
            .unwrap()
            .unwrap()
            .parties
            .iter()
            .find(|party| party.id == root)
            .unwrap()
            .relation,
        MailRelation::Parent
    );
    fixture
        .operation(
            AgentActor::User,
            &send(root, child.id, MailKind::Answer, None, "Yes."),
        )
        .unwrap();
    let envelope = fixture
        .store
        .mail_envelope(root, &items, 60_003)
        .unwrap()
        .unwrap();
    assert!(envelope.owed.is_empty());
    assert_eq!(envelope.answered, vec![question.context.id]);
}

#[test]
fn the_side_the_user_acted_as_gets_one_quiet_copy() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, actor) = running_child(&mut fixture, root);
    let question = ask(&mut fixture, actor, child.id, root);
    let request = send(
        root,
        child.id,
        MailKind::Answer,
        Some(question),
        "Use main.",
    );
    let answer = accepted(fixture.operation(AgentActor::User, &request).unwrap());
    fixture.operation(AgentActor::User, &request).unwrap();
    let inbox = fixture.store.read_agent_inbox(root, 0, 8).unwrap();
    let copies = inbox
        .iter()
        .filter(|item| item.item.mail.kind == MailKind::Status)
        .collect::<Vec<_>>();
    assert_eq!(copies.len(), 1, "{inbox:?}");
    let copy = copies[0];
    let context = copy.context.as_ref().unwrap();
    assert!(context.quiet);
    assert_eq!(
        context.event,
        Some(MailEvent::UserActed {
            mail: answer.context.id,
            mail_kind: MailKind::Answer,
            peer: child.id,
        })
    );
    assert_eq!((copy.item.mail.from, copy.item.mail.to), (root, root));
    let short = short_id(answer.context.id);
    let asked = short_id(question);
    assert_eq!(
        copy.item.mail.body,
        format!(
            "The user, acting as you, sent answer {short} to Research child, replying to {asked}:\nUse main."
        )
    );
    // Mail the session's own turn sends makes no copy.
    let before = fixture.store.mailbox_cursor(child.id).unwrap().accepted;
    ask(&mut fixture, actor, child.id, root);
    assert_eq!(
        fixture.store.mailbox_cursor(child.id).unwrap().accepted,
        before
    );
}

/// Quiet copies of what the user sent as a parent wait for its next turn
/// that starts for another reason, so they never count toward the unread
/// limit that refuses its child's mail, while waking mail still does.
#[test]
fn quiet_copies_never_refuse_a_childs_mail_to_its_parent() {
    let mut fixture = Fixture::new();
    fixture.policy.max_pending_mail = NonZeroU16::new(3).unwrap();
    let root = fixture.root;
    let (child, actor) = running_child(&mut fixture, root);
    for body in ["One.", "Two.", "Three."] {
        fixture
            .operation(
                AgentActor::User,
                &send(root, child.id, MailKind::Update, None, body),
            )
            .unwrap();
    }
    let cursor = fixture.store.mailbox_cursor(root).unwrap();
    assert_eq!(cursor.accepted - cursor.consumed, 3, "three quiet copies");
    ask(&mut fixture, actor, child.id, root);
    for body in ["Four.", "Five."] {
        fixture
            .operation(actor, &send(child.id, root, MailKind::Update, None, body))
            .unwrap();
    }
    let text = refusal(
        fixture
            .operation(actor, &send(child.id, root, MailKind::Update, None, "Six."))
            .unwrap_err(),
    );
    assert!(
        text.starts_with("Not sent: your parent has 3 unread messages (limit 3)."),
        "{text}"
    );
}

#[test]
fn wait_timeout_is_due_at_its_deadline() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let lease = fixture.run(root, fixture.branch);
    // A timeout outside one second to one day is refused.
    for seconds in [0, AgentWait::MAX_TIMEOUT_SECONDS + 1] {
        let wait = AgentWait::Child {
            agent_id: child.id,
            timeout_seconds: Some(seconds),
        };
        let invocation = tool_call(
            &mut fixture,
            lease,
            "agent_wait",
            serde_json::to_value(wait).unwrap(),
            EffectKind::ReadOnly,
        );
        let text = refusal(
            fixture
                .store
                .register_agent_wait(lease, invocation, &wait, 1_000)
                .unwrap_err(),
        );
        assert_eq!(
            text,
            "Not waiting: timeout_seconds must be between 1 and 86400."
        );
        settle_wait_call(&mut fixture, lease, invocation);
    }
    let wait = AgentWait::Child {
        agent_id: child.id,
        timeout_seconds: Some(60),
    };
    let invocation = tool_call(
        &mut fixture,
        lease,
        "agent_wait",
        serde_json::to_value(wait).unwrap(),
        EffectKind::ReadOnly,
    );
    assert!(
        fixture
            .store
            .register_agent_wait(lease, invocation, &wait, 1_000)
            .unwrap()
    );
    settle_wait(&mut fixture, lease, invocation);

    // Before the deadline the notice pass says when it is due.
    assert_eq!(
        fixture.store.send_due_agent_notices(60_999).unwrap(),
        Some(61_000)
    );
    assert!(!candidates(&fixture).contains(&root));
    assert_eq!(fixture.store.mailbox_cursor(root).unwrap().accepted, 0);

    // At the deadline the wait ends with a notice that wakes the waiter; a
    // retry, or a restart, sends nothing more.
    assert_eq!(fixture.store.send_due_agent_notices(61_000).unwrap(), None);
    fixture.reopen();
    assert_eq!(fixture.store.send_due_agent_notices(61_500).unwrap(), None);
    let inbox = fixture.store.read_agent_inbox(root, 0, 8).unwrap();
    assert_eq!(inbox.len(), 1, "{inbox:?}");
    let notice = &inbox[0];
    let context = notice.context.as_ref().unwrap();
    assert_eq!(context.event, Some(MailEvent::WaitTimedOut { wait }));
    assert!(!context.quiet);
    assert_eq!(
        notice.item.mail.body,
        "Your wait for Research child timed out after 60 seconds; it has not finished. Wait again with agent_wait, or carry on without it."
    );
    assert!(fixture.store.agent_wait_is_ready(root).unwrap());
    assert!(candidates(&fixture).contains(&root));
    let woken = fixture
        .store
        .claim_agent_turn(root, "fixture-qwen", 61_500)
        .unwrap()
        .unwrap();
    assert_eq!(
        woken.trigger,
        quip_store::AgentTurnTrigger::WaitResolved { wait }
    );
    assert_eq!(fixture.store.agent_wait(root).unwrap(), None);
    // The child finishing later does not wake it again for the wait.
    let branch = fixture.branch;
    consume(&mut fixture, root, branch, woken.run.lease(), 1);
    run_state(&mut fixture, woken.run.lease(), RunState::Completed);
    fixture
        .store
        .settle_agent_turn(woken.run.id, 61_600)
        .unwrap();
    assert_eq!(fixture.store.send_due_agent_notices(200_000).unwrap(), None);
    assert!(!candidates(&fixture).contains(&root));
}

/// An answer wait that timed out lets its asker give up on the question: it
/// no longer awaits that answer, so the turn it ends next settles with its
/// result. The question stays open, a new wait on it holds again, and the
/// answer still reaches the asker.
#[test]
fn a_timed_out_answer_wait_releases_its_question() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, actor) = running_child(&mut fixture, root);
    let AgentActor::Session { lease, .. } = actor else {
        unreachable!()
    };
    let question = ask(&mut fixture, actor, child.id, root);
    assert!(fixture.store.agent_awaits_answer(child.id).unwrap());
    let wait = AgentWait::Answer {
        correlation_id: question,
        timeout_seconds: Some(1),
    };
    let invocation = tool_call(
        &mut fixture,
        lease,
        "agent_wait",
        serde_json::to_value(wait).unwrap(),
        EffectKind::Mutating,
    );
    assert!(
        fixture
            .store
            .register_agent_wait(lease, invocation, &wait, 1_000)
            .unwrap()
    );
    settle_wait(&mut fixture, lease, invocation);
    assert_eq!(fixture.store.send_due_agent_notices(5_000).unwrap(), None);
    let notice = newest(&fixture, child.id);
    assert_eq!(
        notice.context.as_ref().unwrap().event,
        Some(MailEvent::WaitTimedOut { wait })
    );
    let short = short_id(question);
    assert_eq!(
        notice.item.mail.body,
        format!(
            "Your wait for the answer to question {short} from Parent chat timed out after 1 second. You no longer wait for it: carry on without it, and you can end your turn and report before it comes. The question stays open, and an answer still reaches you as mail. To wait again, call agent_wait."
        )
    );
    assert!(!fixture.store.agent_awaits_answer(child.id).unwrap());
    // The root still owes the answer, though nobody waits for it.
    let notes = fixture.store.checkpoint_notes(root).unwrap().unwrap();
    assert!(
        notes.contains(&format!(
            "- {question} from Research child (your child agent): "
        )),
        "{notes}"
    );

    // A new wait on the question holds until the answer.
    let woken = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 6_000)
        .unwrap()
        .unwrap();
    let wait = AgentWait::Answer {
        correlation_id: question,
        timeout_seconds: None,
    };
    let invocation = tool_call(
        &mut fixture,
        woken.run.lease(),
        "agent_wait",
        serde_json::to_value(wait).unwrap(),
        EffectKind::Mutating,
    );
    assert!(
        fixture
            .store
            .register_agent_wait(woken.run.lease(), invocation, &wait, 6_001)
            .unwrap()
    );
    let answer = accepted(
        fixture
            .operation(
                AgentActor::User,
                &send(root, child.id, MailKind::Answer, Some(question), "Yes."),
            )
            .unwrap(),
    );
    assert_eq!(answer.item.mail.reply_to, Some(question));
    assert_eq!(
        fixture
            .store
            .registered_agent_wait(woken.run.lease(), invocation)
            .unwrap(),
        Some(false)
    );
}

/// A middle agent `a` with a child `b` that asks it a question, waits for
/// the answer with agent_wait, and settles. `a` reads the question and ends
/// its turn awaiting delegated work without answering.
fn middle_reads_and_awaits(fixture: &mut Fixture) -> (AgentRecord, AgentRecord, MailId) {
    middle_reads(fixture, None)
}

/// Like `middle_reads_and_awaits`; the turn of `a` that reads the question
/// also sends `relay` to the root as a question of its own.
fn middle_reads(fixture: &mut Fixture, relay: Option<&str>) -> (AgentRecord, AgentRecord, MailId) {
    let root = fixture.root;
    let (a, a_actor) = running_child(fixture, root);
    let AgentActor::Session { lease: a_lease, .. } = a_actor else {
        unreachable!()
    };
    let (b, b_actor) = running_child(fixture, a.id);
    let AgentActor::Session { lease: b_lease, .. } = b_actor else {
        unreachable!()
    };
    let question = accepted(
        fixture
            .operation(
                b_actor,
                &send(b.id, a.id, MailKind::Question, None, "Which API?"),
            )
            .unwrap(),
    );
    let wait = AgentWait::Answer {
        correlation_id: question.context.id,
        timeout_seconds: None,
    };
    let invocation = tool_call(
        fixture,
        b_lease,
        "agent_wait",
        serde_json::to_value(wait).unwrap(),
        EffectKind::Mutating,
    );
    assert!(
        fixture
            .store
            .register_agent_wait(b_lease, invocation, &wait, 9)
            .unwrap()
    );
    settle_wait(fixture, b_lease, invocation);
    let b_now = fixture.store.get_agent(b.id).unwrap();
    fixture
        .operation(AgentActor::Controller, &change(&b_now, AgentState::Waiting))
        .unwrap();
    consume(fixture, a.id, a.branch_id, a_lease, question.item.sequence);
    if let Some(body) = relay {
        fixture
            .operation(a_actor, &send(a.id, root, MailKind::Question, None, body))
            .unwrap();
    }
    run_state(fixture, a_lease, RunState::Completed);
    await_delegated_work(fixture, a.id);
    (a, b, question.context.id)
}

/// Settle the agent waiting for its children, as the scheduler does.
fn await_delegated_work(fixture: &mut Fixture, agent: SessionId) {
    let current = fixture.store.get_agent(agent).unwrap();
    fixture
        .operation(
            AgentActor::Controller,
            &AgentRequest {
                id: CommandId::new(),
                command: AgentCommand::Update {
                    id: agent,
                    expected_revision: current.revision,
                    state: AgentState::Waiting,
                    reason: Some("awaiting delegated work".into()),
                    result: None,
                },
            },
        )
        .unwrap();
}

/// The newest message in `session`'s mailbox.
fn newest(fixture: &Fixture, session: SessionId) -> AgentInboxItem {
    let accepted = fixture.store.mailbox_cursor(session).unwrap().accepted;
    fixture
        .store
        .read_agent_inbox(session, accepted.saturating_sub(1), 1)
        .unwrap()
        .pop()
        .unwrap()
}

/// The audit found that a parent awaiting delegated work that read its
/// child's question, while the child waited for the answer, left both idle
/// for ever. The parent now gets a cycle notice that wakes it.
#[test]
fn unanswered_question_to_a_parent_awaiting_delegated_work_notifies_it() {
    let mut fixture = Fixture::new();
    let (a, b, question) = middle_reads_and_awaits(&mut fixture);
    let candidates = fixture.store.agent_candidates(None, 32).unwrap();
    assert!(!candidates.contains(&a.id) && !candidates.contains(&b.id));
    assert_eq!(fixture.store.send_due_agent_notices(20_000).unwrap(), None);
    let candidates = fixture.store.agent_candidates(None, 32).unwrap();
    assert!(candidates.contains(&a.id), "{candidates:?}");
    assert!(!candidates.contains(&b.id), "{candidates:?}");
    assert!(fixture.store.agent_wake_pending(a.id).unwrap());
    let notice = newest(&fixture, a.id);
    assert_eq!((notice.item.mail.from, notice.item.mail.to), (b.id, a.id));
    let context = notice.context.unwrap();
    assert!(!context.quiet);
    assert_eq!(
        context.event,
        Some(MailEvent::Cycle {
            question,
            path: vec![b.id, a.id],
            notice: 1,
        })
    );
    let claim = fixture
        .store
        .claim_agent_turn(a.id, "fixture-qwen", 20_000)
        .unwrap()
        .unwrap();
    assert!(matches!(
        claim.trigger,
        quip_store::AgentTurnTrigger::Mailbox { mail: Some(id), .. } if id == context.id
    ));
}

#[test]
fn cycle_notices_are_not_duplicated_by_retries() {
    let mut fixture = Fixture::new();
    let (a, _, question) = middle_reads_and_awaits(&mut fixture);
    fixture.store.send_due_agent_notices(20_000).unwrap();
    let accepted = fixture.store.mailbox_cursor(a.id).unwrap().accepted;
    let first = newest(&fixture, a.id).item.mail.id;
    // A retry, a later pass and a restart send nothing new while the notice
    // is unread.
    fixture.store.send_due_agent_notices(20_000).unwrap();
    fixture.store.send_due_agent_notices(90_000).unwrap();
    fixture.reopen();
    fixture.store.send_due_agent_notices(95_000).unwrap();
    assert_eq!(
        fixture.store.mailbox_cursor(a.id).unwrap().accepted,
        accepted
    );
    assert_eq!(newest(&fixture, a.id).item.mail.id, first);
    assert!(matches!(
        newest(&fixture, a.id).context.unwrap().event,
        Some(MailEvent::Cycle { question: about, notice: 1, .. }) if about == question
    ));
}

/// A middle agent that passed its child's question up to its own parent
/// waits for that answer, so it gets no cycle notice while it does.
#[test]
fn relay_does_not_trigger_cycle_notices() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    // `a` relays the question to the root in the turn that reads it.
    let (a, b, question) = middle_reads(&mut fixture, Some("Which API should b use?"));
    let accepted = fixture.store.mailbox_cursor(a.id).unwrap().accepted;
    assert_eq!(fixture.store.send_due_agent_notices(20_000).unwrap(), None);
    assert_eq!(
        fixture.store.mailbox_cursor(a.id).unwrap().accepted,
        accepted
    );
    assert!(!candidates(&fixture).contains(&a.id));

    // Once the root answers and `a` has read the answer, the relay is over:
    // a cycle remains only if `a` still does not answer.
    let relayed = fixture
        .store
        .read_agent_inbox(root, 0, 8)
        .unwrap()
        .into_iter()
        .find(|item| item.item.mail.kind == MailKind::Question)
        .unwrap()
        .item
        .mail
        .id;
    fixture
        .operation(
            AgentActor::User,
            &send(root, a.id, MailKind::Answer, Some(relayed), "Use v2."),
        )
        .unwrap();
    let through = fixture.store.mailbox_cursor(a.id).unwrap().accepted;
    let current = fixture.store.get_agent(a.id).unwrap();
    let lease = fixture.run_agent(&current);
    consume(&mut fixture, a.id, a.branch_id, lease, through);
    run_state(&mut fixture, lease, RunState::Completed);
    await_delegated_work(&mut fixture, a.id);
    fixture.store.send_due_agent_notices(30_000).unwrap();
    let notice = newest(&fixture, a.id);
    assert_eq!(
        notice.context.unwrap().event,
        Some(MailEvent::Cycle {
            question,
            path: vec![b.id, a.id],
            notice: 1,
        })
    );
}

#[test]
fn reminders_are_due_twice_then_stop() {
    check_reminders(None);
}

#[test]
fn an_old_reminder_cannot_wake_a_finished_agent() {
    for state in [AgentState::Complete, AgentState::Failed] {
        check_reminders(Some(state));
    }
}

fn check_reminders(finish: Option<AgentState>) {
    let mut fixture = Fixture::new();
    fixture.store.set_mail_limits(quip_store::MailLimits {
        spacing_ms: 0,
        ..quip_store::MailLimits::default()
    });
    let root = fixture.root;
    let child = fixture.spawn(root);
    // The root asks its child and waits for the answer with agent_wait; the
    // child reads the question and settles waiting for nothing in return.
    let lease = fixture.run(root, fixture.branch);
    let question = accepted(
        fixture
            .operation(
                AgentActor::Session { id: root, lease },
                &send(root, child.id, MailKind::Question, None, "Which file?"),
            )
            .unwrap(),
    );
    let wait = AgentWait::Answer {
        correlation_id: question.context.id,
        timeout_seconds: None,
    };
    let invocation = tool_call(
        &mut fixture,
        lease,
        "agent_wait",
        serde_json::to_value(wait).unwrap(),
        EffectKind::Mutating,
    );
    assert!(
        fixture
            .store
            .register_agent_wait(lease, invocation, &wait, 9)
            .unwrap()
    );
    settle_wait(&mut fixture, lease, invocation);
    let child_lease = fixture.run_agent(&child);
    consume(
        &mut fixture,
        child.id,
        child.branch_id,
        child_lease,
        question.item.sequence,
    );
    run_state(&mut fixture, child_lease, RunState::Completed);
    let current = fixture.store.get_agent(child.id).unwrap();
    fixture
        .operation(
            AgentActor::Controller,
            &change(&current, AgentState::Waiting),
        )
        .unwrap();

    // The question was accepted at 2; reminders are due 300 s and 600 s later.
    assert_eq!(
        fixture.store.send_due_agent_notices(1_000).unwrap(),
        Some(300_002)
    );
    let accepted = fixture.store.mailbox_cursor(child.id).unwrap().accepted;
    // The second is due 300 s after the first.
    assert_eq!(
        fixture.store.send_due_agent_notices(300_002).unwrap(),
        Some(600_002)
    );
    let first = newest(&fixture, child.id);
    assert_eq!((first.item.mail.from, first.item.mail.to), (root, child.id));
    let context = first.context.as_ref().unwrap();
    assert!(!context.quiet);
    assert_eq!(
        context.event,
        Some(MailEvent::Reminder {
            question: question.context.id,
            asked_at: 2,
            notice: 1,
        })
    );
    let short = short_id(question.context.id);
    assert!(
        first.item.mail.body.starts_with(&format!(
            "Reminder: Parent chat has waited 5 min for your answer to question {short}."
        )),
        "{first:?}"
    );
    assert!(candidates(&fixture).contains(&child.id));
    if let Some(state) = finish {
        let current = fixture.store.get_agent(child.id).unwrap();
        fixture
            .operation(AgentActor::Controller, &change(&current, state))
            .unwrap();
        fixture.reopen();
        assert!(!candidates(&fixture).contains(&child.id));
        assert!(!fixture.store.agent_wake_pending(child.id).unwrap());
        assert!(
            fixture
                .store
                .claim_agent_turn(child.id, "fixture-qwen", 700_000)
                .unwrap()
                .is_none()
        );
        assert_eq!(fixture.store.send_due_agent_notices(700_000).unwrap(), None);
        assert_eq!(
            fixture.store.mailbox_cursor(child.id).unwrap().accepted,
            accepted + 1
        );
        return;
    }
    // While it is unread nothing more is due.
    assert_eq!(fixture.store.send_due_agent_notices(700_000).unwrap(), None);
    assert_eq!(
        fixture.store.mailbox_cursor(child.id).unwrap().accepted,
        accepted + 1
    );
    let read = |fixture: &mut Fixture| {
        let through = fixture.store.mailbox_cursor(child.id).unwrap().accepted;
        let current = fixture.store.get_agent(child.id).unwrap();
        let lease = fixture.run_agent(&current);
        consume(fixture, child.id, child.branch_id, lease, through);
        run_state(fixture, lease, RunState::Completed);
        let current = fixture.store.get_agent(child.id).unwrap();
        fixture
            .operation(
                AgentActor::Controller,
                &change(&current, AgentState::Waiting),
            )
            .unwrap();
    };
    read(&mut fixture);
    // The second is already due; there is no third.
    assert_eq!(fixture.store.send_due_agent_notices(700_000).unwrap(), None);
    assert!(matches!(
        newest(&fixture, child.id).context.unwrap().event,
        Some(MailEvent::Reminder { notice: 2, .. })
    ));
    read(&mut fixture);
    let accepted = fixture.store.mailbox_cursor(child.id).unwrap().accepted;
    assert_eq!(
        fixture.store.send_due_agent_notices(10_000_000).unwrap(),
        None
    );
    assert_eq!(
        fixture.store.mailbox_cursor(child.id).unwrap().accepted,
        accepted
    );
}

#[test]
fn a_root_owner_is_reminded_on_the_user_surface() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, actor) = running_child(&mut fixture, root);
    let AgentActor::Session { lease, .. } = actor else {
        unreachable!()
    };
    let question = accepted(
        fixture
            .operation(
                actor,
                &send(child.id, root, MailKind::Question, None, "Ship it?"),
            )
            .unwrap(),
    );
    run_state(&mut fixture, lease, RunState::Completed);
    let current = fixture.store.get_agent(child.id).unwrap();
    fixture
        .operation(
            AgentActor::Controller,
            &AgentRequest {
                id: CommandId::new(),
                command: AgentCommand::Update {
                    id: child.id,
                    expected_revision: current.revision,
                    state: AgentState::Waiting,
                    reason: Some("awaiting answer".into()),
                    result: None,
                },
            },
        )
        .unwrap();
    let root_lease = fixture.run(root, fixture.branch);
    consume_question(&mut fixture, root_lease, question.item.sequence);
    run_state(&mut fixture, root_lease, RunState::Completed);
    assert_eq!(
        fixture.store.send_due_agent_notices(10_000).unwrap(),
        Some(300_002)
    );
    fixture.store.send_due_agent_notices(300_002).unwrap();
    let reminder = newest(&fixture, root);
    let context = reminder.context.as_ref().unwrap();
    assert!(context.quiet, "the root's reminder starts no turn");
    assert!(matches!(
        context.event,
        Some(MailEvent::Reminder { notice: 1, .. })
    ));
    assert!(
        reminder
            .item
            .mail
            .body
            .ends_with("'Ship it?'. Answer it as this chat with kind answer."),
        "{reminder:?}"
    );
    assert!(!candidates(&fixture).contains(&root));
    // Quiet reminders do not keep the root busy: the second follows.
    assert_eq!(
        fixture.store.send_due_agent_notices(300_003).unwrap(),
        Some(600_002)
    );
    fixture.store.send_due_agent_notices(600_002).unwrap();
    assert!(matches!(
        newest(&fixture, root).context.unwrap().event,
        Some(MailEvent::Reminder { notice: 2, .. })
    ));
    assert_eq!(fixture.store.send_due_agent_notices(900_002).unwrap(), None);
}

/// A root the user stopped after it read a waited-for question shows the
/// reminders to the user, as an idle root does; the stopped run stays as it
/// was.
#[test]
fn a_stopped_root_owner_is_reminded_on_the_user_surface() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (_, question) = super::child_awaiting_answer(&mut fixture);
    let lease = fixture.run(root, fixture.branch);
    consume_question(&mut fixture, lease, question.item.sequence);
    run_state(&mut fixture, lease, RunState::Paused);
    assert_eq!(
        fixture.store.send_due_agent_notices(10_000).unwrap(),
        Some(300_002)
    );
    fixture.store.send_due_agent_notices(300_002).unwrap();
    let reminder = newest(&fixture, root);
    let context = reminder.context.as_ref().unwrap();
    assert!(context.quiet, "{reminder:?}");
    assert!(matches!(
        context.event,
        Some(MailEvent::Reminder { notice: 1, .. })
    ));
    assert_eq!(
        fixture.store.get_run(lease.run_id).unwrap().state,
        RunState::Paused
    );
}

/// A reminder a full mailbox drops is tried again a reminder interval later;
/// the notice pass never asks to run again at a time already past.
#[test]
fn a_dropped_reminder_backs_off() {
    let mut fixture = Fixture::new();
    fixture.store.set_mail_limits(quip_store::MailLimits {
        system_headroom: 0,
        ..quip_store::MailLimits::default()
    });
    let root = fixture.root;
    let (child, question) = super::child_awaiting_answer(&mut fixture);
    let lease = fixture.run(root, fixture.branch);
    consume_question(&mut fixture, lease, question.item.sequence);
    run_state(&mut fixture, lease, RunState::Completed);
    // The user's notes to the child fill the root's mailbox with quiet
    // copies, so its reminder is dropped.
    for number in 0..256 {
        fixture
            .operation(
                AgentActor::User,
                &send(
                    root,
                    child.id,
                    MailKind::Update,
                    None,
                    &format!("Note {number}."),
                ),
            )
            .unwrap();
    }
    let accepted = fixture.store.mailbox_cursor(root).unwrap().accepted;
    for now in [2_000_000, 2_000_001] {
        assert_eq!(
            fixture.store.send_due_agent_notices(now).unwrap(),
            Some(now + 300_000)
        );
    }
    assert_eq!(
        fixture.store.mailbox_cursor(root).unwrap().accepted,
        accepted
    );
}

/// A final response is sent as the answer only when it follows the one
/// question its session owes a waiting asker, and only once; a turn that
/// sent the asker something, or did not read the question, keeps its prose.
#[test]
fn a_final_reply_answers_the_one_waited_question_once() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, question) = super::child_awaiting_answer(&mut fixture);
    let question = question.context.id;
    let lease = fixture.run(root, fixture.branch);
    consume_question(&mut fixture, lease, 1);
    let policy = fixture.policy.clone();
    let reply = |read: Vec<MailId>, sends: Vec<serde_json::Value>| quip_store::FinalReply {
        read,
        sends,
        ..quip_store::FinalReply::new(NodeId::new(), "Keep the old API.".into())
    };
    let unread = reply(Vec::new(), Vec::new());
    assert_eq!(
        fixture
            .store
            .capture_reply(lease.run_id, &unread, &policy, 20)
            .unwrap(),
        None
    );
    let told = reply(
        vec![question],
        vec![serde_json::json!({"recipient": child.id, "kind": "update", "body": "Checking."})],
    );
    assert_eq!(
        fixture
            .store
            .capture_reply(lease.run_id, &told, &policy, 20)
            .unwrap(),
        None
    );
    let elsewhere = reply(
        vec![question],
        vec![serde_json::json!({"recipient": SessionId::new(), "kind": "update", "body": "?"})],
    );
    let id = fixture
        .store
        .capture_reply(lease.run_id, &elsewhere, &policy, 20)
        .unwrap()
        .expect("the prose answers the question");
    let answer = newest(&fixture, child.id);
    assert_eq!(answer.item.mail.id, id);
    assert_eq!(
        (
            answer.item.mail.kind,
            answer.item.mail.from,
            answer.item.mail.reply_to
        ),
        (MailKind::Answer, root, Some(question))
    );
    assert_eq!(answer.item.mail.body, "Keep the old API.");
    let context = answer.context.unwrap();
    assert!(context.captured);
    assert_eq!(context.origin, AgentMailOrigin::Agent);
    assert_eq!(context.correlation_id, question);
    let accepted = fixture.store.mailbox_cursor(child.id).unwrap().accepted;
    // A retry, or another final response, sends nothing more.
    for again in [elsewhere, reply(vec![question], Vec::new())] {
        assert_eq!(
            fixture
                .store
                .capture_reply(lease.run_id, &again, &policy, 21)
                .unwrap(),
            None
        );
    }
    assert_eq!(
        fixture.store.mailbox_cursor(child.id).unwrap().accepted,
        accepted
    );
    // A second answer from the model is refused with the captured one.
    let text = refusal(
        fixture
            .operation(
                AgentActor::Session { id: root, lease },
                &send(root, child.id, MailKind::Answer, Some(question), "Again."),
            )
            .unwrap_err(),
    );
    assert!(
        text.contains("your final message, which Quip sent as the answer"),
        "{text}"
    );
}

/// Without an answer wait, never guess which question or message a
/// completed child's prose concerned.
#[test]
fn a_follow_up_without_a_wait_needs_one_clear_request() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    fixture
        .operation(
            AgentActor::Controller,
            &change(&child, AgentState::Complete),
        )
        .unwrap();
    let parent = AgentActor::Session {
        id: root,
        lease: fixture.run(root, fixture.branch),
    };
    let follow = |fixture: &mut Fixture| {
        let AgentCommand::SendMail(mail) =
            send(root, child.id, MailKind::Question, None, "Which file?").command
        else {
            unreachable!()
        };
        let request = AgentRequest {
            id: CommandId::new(),
            command: AgentCommand::FollowUp {
                id: child.id,
                mail: Some(mail),
            },
        };
        accepted(fixture.operation(parent, &request).unwrap()).item
    };
    let question = follow(&mut fixture);
    let claim = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 10)
        .unwrap()
        .unwrap();
    assert!(claim.answer.is_some());
    consume(
        &mut fixture,
        child.id,
        child.branch_id,
        claim.run.lease(),
        question.sequence,
    );
    let mut reply = quip_store::FinalReply::new(NodeId::new(), "The parser.".into());
    let capture = |fixture: &mut Fixture, reply: &quip_store::FinalReply| {
        fixture
            .store
            .capture_reply(claim.run.id, reply, &fixture.policy, 12)
            .unwrap()
    };
    reply.read = vec![question.mail.id, MailId::new()];
    assert_eq!(capture(&mut fixture, &reply), None);
    reply.read.truncate(1);
    reply.sends.push(serde_json::json!({"recipient": root}));
    assert_eq!(capture(&mut fixture, &reply), None);
    reply.sends.clear();
    follow(&mut fixture);
    assert_eq!(capture(&mut fixture, &reply), None);
}

/// A final response longer than one message carries, or one the runtime
/// read only in part, is sent cut, with a note that says where and how to
/// get the rest.
#[test]
fn a_cut_final_reply_says_so() {
    for (text, bytes) in [
        ("Measured detail line. ".repeat(4_000), None),
        ("The value is 42.".to_owned(), Some(70_000)),
    ] {
        let mut fixture = Fixture::new();
        let root = fixture.root;
        let (child, question) = super::child_awaiting_answer(&mut fixture);
        let lease = fixture.run(root, fixture.branch);
        consume_question(&mut fixture, lease, 1);
        let policy = fixture.policy.clone();
        let mut reply = quip_store::FinalReply::new(NodeId::new(), text.clone());
        reply.read = vec![question.context.id];
        if let Some(bytes) = bytes {
            reply.bytes = bytes;
        }
        let whole = reply.bytes;
        fixture
            .store
            .capture_reply(lease.run_id, &reply, &policy, 20)
            .unwrap()
            .expect("the prose answers the question");
        let body = newest(&fixture, child.id).item.mail.body;
        assert!(body.len() <= quip_store::FinalReply::TEXT_BYTES);
        let (kept, marker) = body.rsplit_once("\n\n").unwrap();
        assert!(text.starts_with(kept), "{kept}");
        assert_eq!(
            marker,
            format!(
                "[Quip cut this answer after {} of its {whole} bytes, the most one message carries. Ask Parent chat for the rest.]",
                kept.len()
            )
        );
    }
}

/// An ordinary question from before completion cannot restart the
/// assignment. The parent must never wait forever for that reply.
#[test]
fn completion_resolves_old_answer_waits_without_waking_the_child() {
    for already_finished in [false, true] {
        let mut fixture = Fixture::new();
        let root = fixture.root;
        let (child, _) = running_child(&mut fixture, root);
        let lease = fixture.run(root, fixture.branch);
        let question = ask(
            &mut fixture,
            AgentActor::Session { id: root, lease },
            root,
            child.id,
        );
        let finish = |fixture: &mut Fixture| {
            let current = fixture.store.get_agent(child.id).unwrap();
            fixture
                .operation(
                    AgentActor::Controller,
                    &change(&current, AgentState::Complete),
                )
                .unwrap();
        };
        if already_finished {
            finish(&mut fixture);
        }
        let wait = AgentWait::Answer {
            correlation_id: question,
            timeout_seconds: None,
        };
        let invocation = tool_call(
            &mut fixture,
            lease,
            "agent_wait",
            serde_json::to_value(wait).unwrap(),
            EffectKind::Mutating,
        );
        assert_eq!(
            fixture
                .store
                .register_agent_wait(lease, invocation, &wait, 9)
                .unwrap(),
            !already_finished
        );
        if !already_finished {
            finish(&mut fixture);
        }
        fixture.reopen();
        assert!(!fixture.store.agent_wake_pending(child.id).unwrap());
        assert!(!fixture.store.agent_awaits_answer(root).unwrap());
        assert_eq!(
            fixture
                .store
                .registered_agent_wait(lease, invocation)
                .unwrap(),
            Some(false)
        );
    }
}

#[test]
fn checkpoint_notes_count_held_mail_and_are_absent_without_relations() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    assert_eq!(fixture.store.checkpoint_notes(root).unwrap(), None);
    let (child, actor) = running_child(&mut fixture, root);
    // The root has no live run, and the engine is stopped: its mail is held.
    fixture.policy.engine_available = false;
    for body in ["First finding.", "Second finding."] {
        let held = accepted(
            fixture
                .operation(actor, &send(child.id, root, MailKind::Update, None, body))
                .unwrap(),
        );
        assert!(matches!(
            held.delivery.as_ref().map(|delivery| &delivery.decision),
            Some(DeliveryDecision::Held {
                reason: HoldReason::EngineStopped
            })
        ));
    }
    let notes = fixture.store.checkpoint_notes(child.id).unwrap().unwrap();
    assert!(
        notes.contains("Held mail, which its recipient reads when that changes:\n- 2 messages you sent to your parent,"),
        "{notes}"
    );
    let notes = fixture.store.checkpoint_notes(root).unwrap().unwrap();
    assert!(
        notes.contains(&format!(
            "Your child agents:\n- Research child ({}): running",
            child.id
        )),
        "{notes}"
    );
    assert!(!notes.contains("Held mail"), "{notes}");
    assert!(
        notes.contains("Child results arrive automatically."),
        "{notes}"
    );
    assert!(notes.contains("agent_wait kind=child"), "{notes}");
}
