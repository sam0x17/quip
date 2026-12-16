//! Waking mail: every kind wakes, status mail, refusals, routing, the read
//! cursor and the limits on mail-started turns.

use super::*;
use quip_store::{AgentClaim, AgentTurnTrigger, MailLimits};

const HOUR: u64 = 60 * 60 * 1000;

/// A running child and its executor's actor.
fn running_child(fixture: &mut Fixture) -> (AgentRecord, AgentActor) {
    let child = fixture.spawn(fixture.root);
    let lease = fixture.run_agent(&child);
    (
        child.clone(),
        AgentActor::Session {
            id: child.id,
            lease,
        },
    )
}

fn delivery(envelope: &AgentMailEnvelope) -> &MailDelivery {
    envelope.delivery.as_ref().expect("a decision")
}

/// Read the root's mail through `through` in its turn, finish the turn and
/// settle it at `at`.
fn root_turn(fixture: &mut Fixture, claim: &quip_store::AgentTurnClaim, through: u64, at: u64) {
    let (root, branch) = (fixture.root, fixture.branch);
    consume(fixture, root, branch, claim.run.lease(), through);
    run_state(fixture, claim.run.lease(), RunState::Completed);
    fixture.store.settle_agent_turn(claim.run.id, at).unwrap();
}

fn update(
    fixture: &mut Fixture,
    actor: AgentActor,
    child: SessionId,
    body: &str,
) -> AgentMailEnvelope {
    let root = fixture.root;
    accepted(
        fixture
            .operation(actor, &send(child, root, MailKind::Update, None, body))
            .unwrap(),
    )
}

#[test]
fn update_wakes_an_idle_root() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, actor) = running_child(&mut fixture);
    let progress = update(&mut fixture, actor, child.id, "Halfway done.");
    assert_eq!(
        delivery(&progress),
        &MailDelivery {
            decision: DeliveryDecision::Wake,
            text: "Sent.".into()
        }
    );
    assert!(candidates(&fixture).contains(&root));
    let woken = fixture
        .store
        .claim_agent_turn(root, "fixture-qwen", 5)
        .unwrap()
        .unwrap();
    assert_eq!(
        woken.trigger,
        AgentTurnTrigger::Mailbox {
            sequence: progress.item.sequence,
            mail: Some(progress.context.id),
        }
    );
    // No user message is appended for the turn; its origin says why it ran.
    assert!(
        fixture
            .store
            .read_branch(fixture.branch, None, 10)
            .unwrap()
            .is_empty()
    );
    let origin = fixture.store.run_origin(woken.run.id).unwrap().unwrap();
    assert!(origin.mail_started);
    assert_eq!(origin.sender, Some(child.id));
    assert_eq!(origin.kind, AgentTurnKind::Work);
    assert_eq!(origin.started_at, Some(5));
    // A run that Quip did not start has no origin record.
    let AgentActor::Session { lease, .. } = actor else {
        unreachable!()
    };
    assert!(fixture.store.run_origin(lease.run_id).unwrap().is_none());
}

#[test]
fn update_from_another_child_wakes_a_waiting_root_and_keeps_its_wait() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let awaited = fixture.spawn(root);
    let (other, actor) = running_child(&mut fixture);
    let lease = fixture.run(root, fixture.branch);
    let wait = AgentWait::Child {
        agent_id: awaited.id,
        timeout_seconds: None,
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
            .register_agent_wait(lease, invocation, &wait, 9)
            .unwrap()
    );
    settle_wait(&mut fixture, lease, invocation);
    assert!(!candidates(&fixture).contains(&root));

    let progress = update(&mut fixture, actor, other.id, "The other fixture passed.");
    assert!(candidates(&fixture).contains(&root));
    let woken = fixture
        .store
        .claim_agent_turn(root, "fixture-qwen", 10)
        .unwrap()
        .unwrap();
    assert_eq!(
        woken.trigger,
        AgentTurnTrigger::Mailbox {
            sequence: progress.item.sequence,
            mail: Some(progress.context.id),
        }
    );
    assert_eq!(fixture.store.agent_wait(root).unwrap(), Some(wait));
}

#[test]
fn mail_to_a_cancelled_agent_is_refused_for_every_kind() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let question = accepted(
        fixture
            .operation(
                AgentActor::User,
                &send(child.id, root, MailKind::Question, None, "Which fixture?"),
            )
            .unwrap(),
    );
    fixture
        .operation(AgentActor::User, &change(&child, AgentState::Cancelled))
        .unwrap();
    for (kind, reply_to) in [
        (MailKind::Update, None),
        (MailKind::Question, None),
        (MailKind::Answer, Some(question.context.id)),
        (MailKind::Redirect, None),
        (MailKind::Result, None),
    ] {
        let error = fixture
            .operation(
                AgentActor::User,
                &send(root, child.id, kind, reply_to, "Are you there?"),
            )
            .unwrap_err();
        assert!(
            matches!(&error, StoreError::Conflict(text)
                if text.starts_with("Not sent: Research child was cancelled at ")
                    && text.ends_with(" and cannot receive mail. Use agent_spawn for new work.")),
            "{kind:?}: {error:?}"
        );
    }
    // Quip's own reports are not sent to it either.
    assert_eq!(
        fixture
            .store
            .send_status(root, child.id, MailEvent::Resumed { by_user: true }, "k", 3)
            .unwrap(),
        None
    );
    // Only the copy of the question the user sent as it, before it was
    // cancelled, reached it.
    assert_eq!(fixture.store.mailbox_cursor(child.id).unwrap().accepted, 1);
}

#[test]
fn mail_to_a_deleted_chat_is_refused() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let chat = fixture.store.get_session(root).unwrap();
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::ArchiveSession {
                session_id: root,
                expected_revision: chat.metadata_revision,
            }),
            3,
        )
        .unwrap();
    for (from, to, name) in [
        (root, child.id, "Research child"),
        (child.id, root, "Parent chat"),
    ] {
        for kind in [MailKind::Update, MailKind::Question] {
            let error = fixture
                .operation(AgentActor::User, &send(from, to, kind, None, "Hello?"))
                .unwrap_err();
            assert!(
                matches!(&error, StoreError::Conflict(text)
                    if text.starts_with(&format!("Not sent: {name} was deleted at "))),
                "{error:?}"
            );
        }
    }
    // Deleting the chat deleted every correspondent, so nobody is told.
    assert_eq!(fixture.store.mailbox_cursor(root).unwrap().accepted, 0);
}

#[test]
fn undelivered_mail_is_reported_once_when_its_recipient_is_cancelled() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let lease = fixture.run(root, fixture.branch);
    let question = accepted(
        fixture
            .operation(
                AgentActor::Session { id: root, lease },
                &send(root, child.id, MailKind::Question, None, "Which fixture?"),
            )
            .unwrap(),
    );
    // The user's own message is the user's to remember.
    fixture
        .operation(
            AgentActor::User,
            &send(root, child.id, MailKind::Update, None, "Take your time."),
        )
        .unwrap();
    run_state(&mut fixture, lease, RunState::Completed);

    let cancel = change(&child, AgentState::Cancelled);
    let cancelled = fixture.operation(AgentActor::User, &cancel).unwrap();
    let replayed = fixture.operation(AgentActor::User, &cancel).unwrap();
    assert_eq!(replayed.disposition, CommandDisposition::Replayed);
    assert_eq!(replayed.outcome, cancelled.outcome);
    let mut inbox = fixture.store.read_agent_inbox(root, 0, 10).unwrap();
    // The root first holds its quiet copy of what the user sent as it.
    let copy = inbox.remove(0);
    assert!(matches!(
        copy.context.as_ref().unwrap().event,
        Some(MailEvent::UserActed { mail_kind: MailKind::Update, peer, .. }) if peer == child.id
    ));
    assert_eq!(inbox.len(), 2, "{inbox:?}");
    for item in &inbox {
        assert_eq!(item.item.mail.kind, MailKind::Status);
        assert_eq!(item.item.mail.from, child.id);
        assert_eq!(
            item.context.as_ref().unwrap().origin,
            AgentMailOrigin::System
        );
    }
    assert!(matches!(
        inbox[0].context.as_ref().unwrap().event,
        Some(MailEvent::Cancelled { .. })
    ));
    assert_eq!(
        inbox[1].context.as_ref().unwrap().event,
        Some(MailEvent::Undelivered {
            recipient: child.id,
            mail: vec![question.context.id],
            reason: "was cancelled (no reason recorded)".into(),
        })
    );
    assert_eq!(
        inbox[1].item.mail.body,
        format!(
            "1 message you sent to Research child will not be read: Research child was cancelled (no reason recorded). Unread: {}.",
            question.context.id
        )
    );
    // The reports wake the idle root.
    assert!(candidates(&fixture).contains(&root));
}

#[test]
fn mail_turn_spacing_coalesces_a_burst() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, actor) = running_child(&mut fixture);
    let first = update(&mut fixture, actor, child.id, "Started.");
    let claim = fixture
        .store
        .claim_agent_turn(root, "fixture-qwen", 500)
        .unwrap()
        .unwrap();
    root_turn(&mut fixture, &claim, first.item.sequence, 1_000);

    let burst = ["One.", "Two.", "Three."].map(|body| update(&mut fixture, actor, child.id, body));
    for envelope in &burst {
        assert_eq!(
            delivery(envelope),
            &MailDelivery {
                decision: DeliveryDecision::Deferred { until: 3_000 },
                text: "Sent and deferred until 1970-01-01 00:00:03 UTC (rate limit). Your parent reads it then."
                    .into(),
            }
        );
    }
    assert_eq!(
        fixture
            .store
            .try_claim_agent_turn(root, "fixture-qwen", 2_999)
            .unwrap(),
        AgentClaim::Deferred(3_000)
    );
    let AgentClaim::Started(claim) = fixture
        .store
        .try_claim_agent_turn(root, "fixture-qwen", 3_000)
        .unwrap()
    else {
        panic!("expected the burst to start one turn");
    };
    assert_eq!(
        claim.trigger,
        AgentTurnTrigger::Mailbox {
            sequence: burst[0].item.sequence,
            mail: Some(burst[0].context.id),
        }
    );
    // One turn reads the whole burst.
    root_turn(&mut fixture, &claim, burst[2].item.sequence, 3_100);
    assert!(!candidates(&fixture).contains(&root));
}

#[test]
fn hourly_cap_defers_visibly() {
    let mut fixture = Fixture::new();
    fixture.store.set_mail_limits(MailLimits {
        spacing_ms: 0,
        hourly_cap: 2,
        ..MailLimits::default()
    });
    let root = fixture.root;
    let (child, actor) = running_child(&mut fixture);
    for at in [10, 20] {
        let mail = update(&mut fixture, actor, child.id, "Progress.");
        let claim = fixture
            .store
            .claim_agent_turn(root, "fixture-qwen", at)
            .unwrap()
            .unwrap();
        root_turn(&mut fixture, &claim, mail.item.sequence, at + 1);
    }
    let held = update(&mut fixture, actor, child.id, "More progress.");
    assert_eq!(
        delivery(&held).decision,
        DeliveryDecision::Deferred { until: 10 + HOUR }
    );
    assert!(
        delivery(&held)
            .text
            .starts_with("Sent and deferred until 1970-01-01 01:00:00 UTC (rate limit)."),
        "{:?}",
        delivery(&held)
    );
    assert_eq!(
        fixture
            .store
            .try_claim_agent_turn(root, "fixture-qwen", 30)
            .unwrap(),
        AgentClaim::Deferred(10 + HOUR)
    );
    assert!(matches!(
        fixture
            .store
            .try_claim_agent_turn(root, "fixture-qwen", 10 + HOUR)
            .unwrap(),
        AgentClaim::Started(_)
    ));
}

#[test]
fn user_mail_skips_spacing_and_cap() {
    let mut fixture = Fixture::new();
    fixture.store.set_mail_limits(MailLimits {
        hourly_cap: 1,
        ..MailLimits::default()
    });
    let root = fixture.root;
    let (child, actor) = running_child(&mut fixture);
    let first = update(&mut fixture, actor, child.id, "Started.");
    let claim = fixture
        .store
        .claim_agent_turn(root, "fixture-qwen", 10)
        .unwrap()
        .unwrap();
    root_turn(&mut fixture, &claim, first.item.sequence, 20);
    let agent = update(&mut fixture, actor, child.id, "Agent progress.");
    assert!(matches!(
        delivery(&agent).decision,
        DeliveryDecision::Deferred { .. }
    ));
    // The user, acting as the child, is not rate limited, and its message
    // carries the agent's unread mail with it.
    let user = update(&mut fixture, AgentActor::User, child.id, "From the user.");
    assert_eq!(delivery(&user).decision, DeliveryDecision::Wake);
    let claim = fixture
        .store
        .claim_agent_turn(root, "fixture-qwen", 21)
        .unwrap()
        .unwrap();
    assert_eq!(
        claim.trigger,
        AgentTurnTrigger::Mailbox {
            sequence: agent.item.sequence,
            mail: Some(agent.context.id),
        }
    );
}

#[test]
fn quiet_mail_never_starts_a_turn() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let reconciled = MailEvent::Reconciled {
        tool: ToolInvocationId::new(),
        name: "bash".into(),
        succeeded: true,
    };
    // A note to itself, and a quiet event from a child.
    for (from, key) in [(root, "self"), (child.id, "child")] {
        assert!(
            fixture
                .store
                .send_status(from, root, reconciled.clone(), key, 3)
                .unwrap()
                .is_some()
        );
    }
    let inbox = fixture.store.read_agent_inbox(root, 0, 10).unwrap();
    assert!(
        inbox
            .iter()
            .all(|item| item.context.as_ref().unwrap().quiet)
    );
    assert!(!candidates(&fixture).contains(&root));
    assert!(
        fixture
            .store
            .claim_agent_turn(root, "fixture-qwen", 5)
            .unwrap()
            .is_none()
    );
    // Nor does it continue a turn at its final boundary.
    let lease = fixture.run(root, fixture.branch);
    assert!(matches!(
        fixture.store.advance_input(lease, true, 6).unwrap(),
        InputAdvance::Finished(_)
    ));
    // The same report is recorded once.
    fixture
        .store
        .send_status(root, root, reconciled, "self", 7)
        .unwrap();
    assert_eq!(fixture.store.mailbox_cursor(root).unwrap().accepted, 2);
}

#[test]
fn status_mail_has_headroom_over_a_full_mailbox() {
    let mut fixture = Fixture::new();
    fixture.policy.max_pending_mail = NonZeroU16::new(2).unwrap();
    fixture.store.set_mail_limits(MailLimits {
        system_headroom: 1,
        ..MailLimits::default()
    });
    let root = fixture.root;
    let (child, actor) = running_child(&mut fixture);
    let other = fixture.spawn(root);
    for body in ["One.", "Two."] {
        update(&mut fixture, actor, child.id, body);
    }
    assert!(matches!(
        fixture.operation(
            actor,
            &send(child.id, root, MailKind::Update, None, "Three.")
        ),
        Err(StoreError::Busy(_))
    ));
    let child = fixture.store.get_agent(child.id).unwrap();
    let mut complete = change(&child, AgentState::Complete);
    let AgentCommand::Update { reason, .. } = &mut complete.command else {
        unreachable!()
    };
    *reason = Some("Done.".into());
    fixture
        .operation(AgentActor::Controller, &complete)
        .unwrap();
    let inbox = fixture.store.read_agent_inbox(root, 0, 10).unwrap();
    assert_eq!(inbox.len(), 3);
    assert_eq!(
        inbox[2].context.as_ref().unwrap().event,
        Some(MailEvent::Completed {
            summary: "Done.".into(),
            result_mail: None
        })
    );
    // Past the headroom the report is dropped, never the transition.
    fixture
        .operation(AgentActor::Controller, &change(&other, AgentState::Failed))
        .unwrap();
    assert_eq!(
        fixture.store.get_agent(other.id).unwrap().state,
        AgentState::Failed
    );
    assert_eq!(fixture.store.mailbox_cursor(root).unwrap().accepted, 3);
}

#[test]
fn models_cannot_send_status_mail() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, actor) = running_child(&mut fixture);
    for (actor, kind) in [
        (actor, MailKind::Status),
        (actor, MailKind::Unknown),
        (AgentActor::User, MailKind::Status),
    ] {
        let error = fixture
            .operation(actor, &send(child.id, root, kind, None, "Completed."))
            .unwrap_err();
        assert!(
            matches!(&error, StoreError::Invalid(text)
                if text == "Not sent: status messages come only from Quip. Send an update instead."),
            "{error:?}"
        );
    }
    assert_eq!(fixture.store.mailbox_cursor(root).unwrap().accepted, 0);
}

#[test]
fn reply_to_routes_without_a_recipient() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let other = fixture.spawn(root);
    let question = accepted(
        fixture
            .operation(
                AgentActor::User,
                &send(root, child.id, MailKind::Question, None, "Ready?"),
            )
            .unwrap(),
    );
    assert_eq!(
        fixture
            .store
            .reply_recipient(child.id, question.context.id)
            .unwrap(),
        root
    );
    assert_eq!(
        fixture
            .store
            .reply_recipient(root, question.context.id)
            .unwrap(),
        child.id
    );
    let short = short_id(question.context.id);
    assert!(matches!(
        fixture.store.reply_recipient(other.id, question.context.id),
        Err(StoreError::Invalid(text)) if text.starts_with(&format!("Not sent: {short} is not a message to or from you."))
    ));
}

#[test]
fn read_cursor_advances_with_the_next_assistant_message() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    fixture
        .operation(
            AgentActor::User,
            &send(root, child.id, MailKind::Update, None, "Use the new API."),
        )
        .unwrap();
    let lease = fixture.run_agent(&child);
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::MarkMailDelivered {
                session_id: child.id,
                through: 1,
            }),
            5,
        )
        .unwrap();
    let (_, items) = fixture.store.pending_agent_context(child.id, 10).unwrap();
    let append = |fixture: &mut Fixture, payload, consume_mail| {
        let revision = fixture
            .store
            .get_branch(child.branch_id)
            .unwrap()
            .context_revision;
        fixture
            .store
            .execute(
                &CommandRequest::new(Command::AppendNode {
                    session_id: child.id,
                    branch_id: child.branch_id,
                    expected_revision: revision,
                    id: NodeId::new(),
                    payload,
                    lease: Some(lease),
                    consume_mail,
                }),
                5,
            )
            .unwrap();
    };
    append(
        &mut fixture,
        NodePayload::AgentMail {
            items,
            framing: None,
            envelope: None,
        },
        Some(MailConsumption {
            expected_consumed: 0,
            through: 1,
        }),
    );
    let cursor = fixture.store.mailbox_cursor(child.id).unwrap();
    assert_eq!((cursor.consumed, cursor.read), (1, 0));
    append(
        &mut fixture,
        NodePayload::Message(Message::text(Role::Assistant, "Switching to the new API.")),
        None,
    );
    let cursor = fixture.store.mailbox_cursor(child.id).unwrap();
    assert_eq!((cursor.consumed, cursor.read), (1, 1));
}

#[test]
fn upsert_replaces_the_turn_cause() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let first = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 5)
        .unwrap()
        .unwrap();
    assert_eq!(first.trigger, AgentTurnTrigger::Initial);
    run_state(&mut fixture, first.run.lease(), RunState::Paused);
    let running = fixture.store.get_agent(child.id).unwrap();
    fixture
        .operation(AgentActor::User, &change(&running, AgentState::Paused))
        .unwrap();
    let note = accepted(
        fixture
            .operation(
                AgentActor::User,
                &send(
                    root,
                    child.id,
                    MailKind::Update,
                    None,
                    "Check the tests too.",
                ),
            )
            .unwrap(),
    );
    let paused = fixture.store.get_agent(child.id).unwrap();
    fixture
        .operation(AgentActor::User, &change(&paused, AgentState::Pending))
        .unwrap();
    let resumed = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 8)
        .unwrap()
        .unwrap();
    assert_eq!(resumed.run.id, first.run.id);
    let expected = AgentTurnTrigger::Mailbox {
        sequence: note.item.sequence,
        mail: Some(note.context.id),
    };
    assert_eq!(resumed.trigger, expected);
    assert_eq!(
        fixture
            .store
            .agent_turn(first.run.id)
            .unwrap()
            .unwrap()
            .trigger,
        expected
    );
    let origin = fixture.store.run_origin(first.run.id).unwrap().unwrap();
    assert_eq!((origin.started_at, origin.settled_at), (Some(8), None));
}

/// Stage all of `session`'s unread mail into the run of `lease`, as a model
/// request does, and return it.
pub(super) fn stage(
    fixture: &mut Fixture,
    session: SessionId,
    branch: BranchId,
    lease: RunLease,
) -> Vec<AgentInboxItem> {
    let accepted = fixture.store.mailbox_cursor(session).unwrap().accepted;
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::MarkMailDelivered {
                session_id: session,
                through: accepted,
            }),
            11,
        )
        .unwrap();
    let (cursor, items) = fixture.store.pending_agent_context(session, 64).unwrap();
    let through = items.last().expect("unread mail").item.sequence;
    let revision = fixture.store.get_branch(branch).unwrap().context_revision;
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::AppendNode {
                session_id: session,
                branch_id: branch,
                expected_revision: revision,
                id: NodeId::new(),
                payload: NodePayload::AgentMail {
                    items: items.clone(),
                    framing: None,
                    envelope: None,
                },
                lease: Some(lease),
                consume_mail: Some(MailConsumption {
                    expected_consumed: cursor.consumed,
                    through,
                }),
            }),
            11,
        )
        .unwrap();
    items
}

/// Start the root's turn for its unread mail, read the mail and reply in
/// text only, as a model that acknowledges a notice does. Return what the
/// turn read.
fn acknowledge(fixture: &mut Fixture, at: u64) -> Vec<AgentInboxItem> {
    let (root, branch) = (fixture.root, fixture.branch);
    let AgentClaim::Started(claim) = fixture
        .store
        .try_claim_agent_turn(root, "fixture-qwen", at)
        .unwrap()
    else {
        panic!("expected the root's mail to start a turn");
    };
    let lease = claim.run.lease();
    let read = stage(fixture, root, branch, lease);
    let revision = fixture.store.get_branch(branch).unwrap().context_revision;
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::AppendNode {
                session_id: root,
                branch_id: branch,
                expected_revision: revision,
                id: NodeId::new(),
                payload: NodePayload::Message(Message::text(Role::Assistant, "Noted.")),
                lease: Some(lease),
                consume_mail: None,
            }),
            at,
        )
        .unwrap();
    assert!(matches!(
        fixture.store.advance_input(lease, true, at).unwrap(),
        InputAdvance::Finished(_)
    ));
    fixture.store.settle_agent_turn(claim.run.id, at).unwrap();
    read
}

/// The update-only exchanges counted between the root and `child`.
fn chatter(fixture: &Fixture, child: SessionId) -> u32 {
    rusqlite::Connection::open(&fixture.path)
        .unwrap()
        .query_row(
            "SELECT coalesce((SELECT chatter FROM agent_edges
                              WHERE parent_id = ?1 AND child_id = ?2), 0)",
            [fixture.root.to_string(), child.to_string()],
            |row| row.get(0),
        )
        .unwrap()
}

fn event(item: &AgentInboxItem) -> Option<&MailEvent> {
    item.context
        .as_ref()
        .and_then(|context| context.event.as_ref())
}

/// Updates that the parent only acknowledges stop waking it, but the child's
/// completion still does, though the child sent no mail about it, and it
/// ends the exchange.
#[test]
fn a_finished_child_wakes_its_parent_after_updates_stop_waking_it() {
    let mut fixture = Fixture::new();
    fixture.store.set_mail_limits(MailLimits {
        spacing_ms: 0,
        ..MailLimits::default()
    });
    let root = fixture.root;
    let (child, actor) = running_child(&mut fixture);
    for round in 1..=4 {
        update(&mut fixture, actor, child.id, &format!("Progress {round}."));
        acknowledge(&mut fixture, 10 * round);
    }
    assert_eq!(chatter(&fixture, child.id), 4);
    let held = update(&mut fixture, actor, child.id, "Progress 5.");
    assert_eq!(delivery(&held).decision, DeliveryDecision::Queued);
    assert!(!candidates(&fixture).contains(&root));

    // The child ends its run with a final response and no mail.
    let AgentActor::Session { lease, .. } = actor else {
        unreachable!()
    };
    run_state(&mut fixture, lease, RunState::Completed);
    let running = fixture.store.get_agent(child.id).unwrap();
    let mut complete = change(&running, AgentState::Complete);
    let AgentCommand::Update { reason, .. } = &mut complete.command else {
        unreachable!()
    };
    *reason = Some("Found the value 42.".into());
    fixture
        .operation(AgentActor::Controller, &complete)
        .unwrap();
    assert_eq!(chatter(&fixture, child.id), 0);
    assert!(candidates(&fixture).contains(&root));
    let read = acknowledge(&mut fixture, 100);
    assert_eq!(read.len(), 2);
    assert_eq!(read[0].item.mail.id, held.item.mail.id);
    assert_eq!(
        event(&read[1]),
        Some(&MailEvent::Completed {
            summary: "Found the value 42.".into(),
            result_mail: None,
        })
    );
}

/// Past the limit, notices that the user paused or resumed a child wait like
/// updates, but its failure, its cancellation or a pause by Quip wakes the
/// parent.
#[test]
fn reports_that_need_the_parent_wake_it_past_the_limit() {
    for (actor, state) in [
        (AgentActor::Controller, AgentState::Failed),
        (AgentActor::Controller, AgentState::Paused),
        (AgentActor::User, AgentState::Cancelled),
    ] {
        let mut fixture = Fixture::new();
        fixture.store.set_mail_limits(MailLimits {
            spacing_ms: 0,
            ..MailLimits::default()
        });
        let root = fixture.root;
        let child = fixture.spawn(root);
        let toggle = |fixture: &mut Fixture, state| {
            let current = fixture.store.get_agent(child.id).unwrap();
            fixture
                .operation(AgentActor::User, &change(&current, state))
                .unwrap();
        };
        for (round, toggled) in [
            AgentState::Paused,
            AgentState::Pending,
            AgentState::Paused,
            AgentState::Pending,
        ]
        .into_iter()
        .enumerate()
        {
            toggle(&mut fixture, toggled);
            acknowledge(&mut fixture, 10 * (round as u64 + 1));
        }
        assert_eq!(chatter(&fixture, child.id), 4);
        for toggled in [AgentState::Paused, AgentState::Pending] {
            toggle(&mut fixture, toggled);
            assert!(!candidates(&fixture).contains(&root), "{toggled:?}");
        }

        let current = fixture.store.get_agent(child.id).unwrap();
        fixture.operation(actor, &change(&current, state)).unwrap();
        assert!(candidates(&fixture).contains(&root), "{state:?}");
        let read = acknowledge(&mut fixture, 100);
        let events = read.iter().map(event).collect::<Vec<_>>();
        assert!(
            matches!(
                events.as_slice(),
                [
                    Some(MailEvent::Paused {
                        cause: PauseCause::User
                    }),
                    Some(MailEvent::Resumed { by_user: true }),
                    Some(
                        MailEvent::Failed { .. }
                            | MailEvent::Cancelled { .. }
                            | MailEvent::Paused {
                                cause: PauseCause::System
                            }
                    ),
                ]
            ),
            "{state:?}: {events:?}"
        );
    }
}

/// Past the limit, an update to a recipient with a live turn does not
/// continue that turn at its final response, and its sender is told so
/// rather than that the recipient sees it at its next request.
#[test]
fn an_update_past_the_limit_tells_its_sender_it_will_not_continue_a_live_turn() {
    let mut fixture = Fixture::new();
    fixture.store.set_mail_limits(MailLimits {
        spacing_ms: 0,
        ..MailLimits::default()
    });
    let (root, branch) = (fixture.root, fixture.branch);
    let (child, actor) = running_child(&mut fixture);
    for round in 1..=4 {
        update(&mut fixture, actor, child.id, &format!("Progress {round}."));
        acknowledge(&mut fixture, 10 * round);
    }
    // The user starts a turn in the root, and the child sends another update.
    let lease = fixture.run(root, branch);
    let held = update(&mut fixture, actor, child.id, "Progress 5.");
    assert_eq!(
        delivery(&held),
        &MailDelivery {
            decision: DeliveryDecision::Queued,
            text: "Sent. You and your parent have exchanged 4 update-only turns in a row, so updates no longer wake your parent or continue its turn; it reads this at its next model request, which may come only in a later turn. Send a question if you need a reply.".into(),
        }
    );
    let revision = fixture.store.get_branch(branch).unwrap().context_revision;
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::AppendNode {
                session_id: root,
                branch_id: branch,
                expected_revision: revision,
                id: NodeId::new(),
                payload: NodePayload::Message(Message::text(Role::Assistant, "Done.")),
                lease: Some(lease),
                consume_mail: None,
            }),
            60,
        )
        .unwrap();
    assert!(matches!(
        fixture.store.advance_input(lease, true, 60).unwrap(),
        InputAdvance::Finished(_)
    ));
    let cursor = fixture.store.mailbox_cursor(root).unwrap();
    assert_eq!(cursor.accepted - cursor.consumed, 1);
    assert!(!candidates(&fixture).contains(&root));
}

/// An answer that resolves its recipient's registered wait starts that turn
/// at once, because rate limits apply only to turns that mail starts, so its
/// sender is not told it is deferred. Other mail to the same agent is.
#[test]
fn an_answer_to_a_registered_wait_is_not_reported_as_deferred() {
    let mut fixture = Fixture::new();
    let (root, branch) = (fixture.root, fixture.branch);
    let child = fixture.spawn(root);
    let first = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 1)
        .unwrap()
        .unwrap();
    settle_waiting(&mut fixture, child.id, &first.run, "waiting for its parent");
    let root_lease = fixture.run(root, branch);
    let parent = AgentActor::Session {
        id: root,
        lease: root_lease,
    };

    // The parent's update starts a mail turn, in which the child asks and
    // waits for the answer.
    let nudge = accepted(
        fixture
            .operation(
                parent,
                &send(root, child.id, MailKind::Update, None, "Start now."),
            )
            .unwrap(),
    );
    assert_eq!(delivery(&nudge).decision, DeliveryDecision::Wake);
    let turn = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 2)
        .unwrap()
        .unwrap();
    assert!(matches!(turn.trigger, AgentTurnTrigger::Mailbox { .. }));
    let lease = turn.run.lease();
    let question = accepted(
        fixture
            .operation(
                AgentActor::Session {
                    id: child.id,
                    lease,
                },
                &send(child.id, root, MailKind::Question, None, "Which file?"),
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
        EffectKind::ReadOnly,
    );
    assert!(
        fixture
            .store
            .register_agent_wait(lease, invocation, &wait, 2)
            .unwrap()
    );
    settle_wait_call(&mut fixture, lease, invocation);
    settle_waiting(&mut fixture, child.id, &turn.run, "awaiting answer");

    // Spacing defers another update, but not the answer the wait names.
    let more = accepted(
        fixture
            .operation(
                parent,
                &send(root, child.id, MailKind::Update, None, "Take your time."),
            )
            .unwrap(),
    );
    assert!(
        matches!(delivery(&more).decision, DeliveryDecision::Deferred { .. }),
        "{:?}",
        delivery(&more)
    );
    let answer = accepted(
        fixture
            .operation(
                parent,
                &send(
                    root,
                    child.id,
                    MailKind::Answer,
                    Some(question.context.id),
                    "fixture.txt",
                ),
            )
            .unwrap(),
    );
    assert_eq!(
        delivery(&answer),
        &MailDelivery {
            decision: DeliveryDecision::Wake,
            text: "Sent.".into(),
        }
    );
    let AgentClaim::Started(claim) = fixture
        .store
        .try_claim_agent_turn(child.id, "fixture-qwen", 4)
        .unwrap()
    else {
        panic!("expected the answer to start the child's turn at once");
    };
    assert_eq!(claim.trigger, AgentTurnTrigger::WaitResolved { wait });
}

/// Sending the final report resets the edge's chatter counter. An update
/// that was held before completion must not turn into another model call.
#[test]
fn a_finished_assignment_does_not_reopen_for_chatter_or_acknowledgments() {
    for state in [AgentState::Complete, AgentState::Failed] {
        check_quiet_assignment(state);
    }
}

fn check_quiet_assignment(state: AgentState) {
    let mut fixture = Fixture::new();
    fixture.store.set_mail_limits(MailLimits {
        spacing_ms: 0,
        ..MailLimits::default()
    });
    let (root, branch) = (fixture.root, fixture.branch);
    let (child, actor) = running_child(&mut fixture);
    for round in 1..=4 {
        update(&mut fixture, actor, child.id, &format!("Progress {round}."));
        acknowledge(&mut fixture, 10 * round);
    }
    assert_eq!(chatter(&fixture, child.id), 4);
    let parent = AgentActor::Session {
        id: root,
        lease: fixture.run(root, branch),
    };
    let note = send(root, child.id, MailKind::Update, None, "Thanks.");
    let held = accepted(fixture.operation(parent, &note).unwrap());
    assert_eq!(delivery(&held).decision, DeliveryDecision::Queued);
    let AgentActor::Session { lease, .. } = actor else {
        unreachable!()
    };
    run_state(&mut fixture, lease, RunState::Completed);
    let running = fixture.store.get_agent(child.id).unwrap();
    fixture
        .operation(AgentActor::Controller, &change(&running, state))
        .unwrap();
    fixture.store.settle_agent_turn(lease.run_id, 55).unwrap();
    assert_eq!(chatter(&fixture, child.id), 0);
    assert!(!candidates(&fixture).contains(&child.id));
    let ack = accepted(
        fixture
            .operation(
                parent,
                &send(root, child.id, MailKind::Update, None, "Got it."),
            )
            .unwrap(),
    );
    assert_eq!(delivery(&ack).decision, DeliveryDecision::Queued);
    fixture.reopen();
    assert!(!candidates(&fixture).contains(&child.id));
    assert!(
        fixture
            .store
            .claim_agent_turn(child.id, "fixture-qwen", 60)
            .unwrap()
            .is_none()
    );
    let finished = fixture.store.get_agent(child.id).unwrap();
    assert_eq!(finished.state, state);
    let plain = send(root, child.id, MailKind::Question, None, "Which check?");
    let refused = fixture.operation(parent, &plain).unwrap_err();
    assert!(refused.to_string().contains("agent_follow_up"));
    fixture.reopen();
    assert!(!candidates(&fixture).contains(&child.id));
    assert_eq!(fixture.store.get_agent(child.id).unwrap(), finished);

    // The parent deliberately reopens for a reply. Even a full inbox of
    // old updates leaves room for one such request.
    fixture.policy.max_pending_mail = NonZeroU16::new(1).unwrap();
    let AgentCommand::SendMail(mail) = plain.command else {
        unreachable!()
    };
    let follow = AgentRequest {
        id: CommandId::new(),
        command: AgentCommand::FollowUp {
            id: child.id,
            mail: Some(mail),
        },
    };
    let question = accepted(fixture.operation(parent, &follow).unwrap());
    assert_eq!(
        question.context.reopened_assignment,
        Some(finished.assignment_event)
    );
    assert_eq!(
        accepted(fixture.operation(parent, &follow).unwrap()),
        question
    );
    fixture.reopen();
    let answer = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 70)
        .unwrap()
        .unwrap();
    assert!(answer.answer.is_some());
    assert!(
        matches!(answer.trigger,AgentTurnTrigger::Mailbox{mail:Some(id),..} if id==question.context.id)
    );
    assert_eq!(fixture.store.get_agent(child.id).unwrap(), finished);
}

#[test]
fn restart_recovers_a_parent_reopening_a_finished_child_for_one_reply() {
    let mut f = Fixture::new();
    let root = f.root;
    let (child, actor) = running_child(&mut f);
    let AgentActor::Session { lease, .. } = actor else {
        unreachable!()
    };
    run_state(&mut f, lease, RunState::Completed);
    let running = f.store.get_agent(child.id).unwrap();
    f.operation(
        AgentActor::Controller,
        &change(&running, AgentState::Complete),
    )
    .unwrap();
    f.store.settle_agent_turn(lease.run_id, 3).unwrap();
    let recorded = f.store.get_agent(child.id).unwrap();

    let lease = f.run(root, f.branch);
    let body = "What evidence did you find?";
    let invocation = tool_call(
        &mut f,
        lease,
        "agent_follow_up",
        serde_json::json!({"agent_id": child.id, "question": body}),
        EffectKind::Mutating,
    );
    let request = AgentRequest {
        id: CommandId(invocation.0),
        command: AgentCommand::FollowUp {
            id: child.id,
            mail: Some(Box::new(AgentMail {
                id: MailId(invocation.0),
                from: root,
                to: child.id,
                kind: MailKind::Question,
                reply_to: None,
                body: body.into(),
                attachments: vec![],
            })),
        },
    };
    accepted(
        f.operation(AgentActor::Session { id: root, lease }, &request)
            .unwrap(),
    );
    f.reopen();
    f.store.recover_interrupted(13).unwrap();
    let tool = f.store.get_tool(invocation).unwrap();
    assert_eq!(tool.state, ToolState::Settled);
    assert!(!tool.outcome.unwrap().is_error);
    assert!(f.store.recover_interrupted(14).unwrap().is_empty());
    assert_eq!(f.store.mailbox_cursor(child.id).unwrap().accepted, 1);
    assert!(f.store.agent_wake_pending(child.id).unwrap());
    assert_eq!(f.store.get_agent(child.id).unwrap(), recorded);
}
