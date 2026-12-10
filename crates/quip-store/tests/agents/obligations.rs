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
    let short: String = question.to_string().chars().take(8).collect();
    assert_eq!(
        text,
        format!(
            "Not sent: {short} was already answered by the user acting as you at 00:00: 'Use the fixture in the tests directory.'. Send an update with reply_to to add to it."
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
    assert_eq!(envelope.format, 2);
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
            at: 2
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
    let short: String = answer.context.id.to_string().chars().take(8).collect();
    let asked: String = question.to_string().chars().take(8).collect();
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
