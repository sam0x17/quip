//! What the terminal and the CLI show about agent mail: each message's
//! state, the bounded summary of a chat's pending area and resume badges.

use super::*;
use quip_store::{InboxQuery, MailView};

const ENGINE: MailView = MailView::running(PausedRootMail::Hold);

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

fn mail(
    fixture: &mut Fixture,
    actor: AgentActor,
    (from, to): (SessionId, SessionId),
    kind: MailKind,
    reply_to: Option<MailId>,
    body: &str,
) -> AgentMailEnvelope {
    accepted(
        fixture
            .operation(actor, &send(from, to, kind, reply_to, body))
            .unwrap(),
    )
}

fn page(
    fixture: &Fixture,
    session: SessionId,
    query: InboxQuery,
    view: MailView,
    now: u64,
) -> Vec<(String, MailState)> {
    fixture
        .store
        .agent_inbox_page(session, query, view, now)
        .unwrap()
        .into_iter()
        .map(|item| {
            assert!(item.accepted_at.is_some(), "{item:?}");
            (item.item.mail.body, item.state.expect("a state"))
        })
        .collect()
}

fn all() -> InboxQuery {
    InboxQuery {
        limit: 32,
        ..InboxQuery::default()
    }
}

/// The root reads its unread mail in a mail-started turn that settles at
/// `at`.
fn root_reads(fixture: &mut Fixture, at: u64) {
    let (root, branch) = (fixture.root, fixture.branch);
    let claim = fixture
        .store
        .claim_agent_turn(root, "fixture-qwen", at)
        .unwrap()
        .unwrap();
    let through = fixture.store.mailbox_cursor(root).unwrap().accepted;
    consume(fixture, root, branch, claim.run.lease(), through);
    run_state(fixture, claim.run.lease(), RunState::Completed);
    fixture.store.settle_agent_turn(claim.run.id, at).unwrap();
}

/// A finished child may have read an ordinary question before it closed.
/// The answer run for a new parent request must not owe both answers.
#[test]
fn reopening_a_finished_child_only_owes_the_explicit_follow_up() {
    check_reopened_questions(false, false);
}

#[test]
fn a_redirect_does_not_revive_questions_from_the_previous_assignment() {
    check_reopened_questions(true, false);
}

#[test]
fn a_full_parent_inbox_cannot_revive_questions_from_a_completed_assignment() {
    check_reopened_questions(true, true);
}

fn check_reopened_questions(redirect: bool, full: bool) {
    for state in [AgentState::Complete, AgentState::Failed] {
        check_assignment_questions(state, redirect, full);
    }
}

fn check_assignment_questions(state: AgentState, redirect: bool, full: bool) {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, actor) = running_child(&mut fixture);
    let AgentActor::Session { lease, .. } = actor else {
        unreachable!()
    };
    let parent = AgentActor::Session {
        id: root,
        lease: fixture.run(root, fixture.branch),
    };
    let old = mail(
        &mut fixture,
        parent,
        (root, child.id),
        MailKind::Question,
        None,
        "What will you check?",
    );
    consume(
        &mut fixture,
        child.id,
        child.branch_id,
        lease,
        old.item.sequence,
    );
    let unread = InboxQuery {
        unread_only: true,
        ..all()
    };
    assert_eq!(page(&fixture, child.id, unread, ENGINE, 12).len(), 1);
    if full {
        mail(
            &mut fixture,
            actor,
            (child.id, root),
            MailKind::Update,
            None,
            "Filling the mailbox.",
        );
    }
    run_state(&mut fixture, lease, RunState::Completed);
    let cap = fixture.policy.max_pending_mail;
    if full {
        fixture.policy.max_pending_mail = std::num::NonZeroU16::MIN;
        fixture.store.set_mail_limits(quip_store::MailLimits {
            system_headroom: 0,
            ..Default::default()
        });
    }
    let current = fixture.store.get_agent(child.id).unwrap();
    fixture
        .operation(AgentActor::Controller, &change(&current, state))
        .unwrap();
    fixture.store.settle_agent_turn(lease.run_id, 13).unwrap();
    if full {
        assert_eq!(fixture.store.mailbox_cursor(root).unwrap().accepted, 1);
        fixture.policy.max_pending_mail = cap;
    }
    fixture.reopen();
    assert!(!fixture.store.agent_wake_pending(child.id).unwrap());

    if redirect {
        mail(
            &mut fixture,
            parent,
            (root, child.id),
            MailKind::Redirect,
            None,
            "Test the parser",
        );
        assert_eq!(
            fixture
                .store
                .mailbox_summary(child.id, ENGINE, 14)
                .unwrap()
                .open_questions,
            0
        );
    }
    let AgentCommand::SendMail(mail) = send(
        root,
        child.id,
        MailKind::Question,
        None,
        "Which check passed?",
    )
    .command
    else {
        unreachable!()
    };
    let follow = AgentRequest {
        id: CommandId::new(),
        command: AgentCommand::FollowUp {
            id: child.id,
            mail: Some(mail),
        },
    };
    let question = if redirect {
        let AgentCommand::FollowUp {
            mail: Some(mail), ..
        } = follow.command
        else {
            unreachable!()
        };
        let question = accepted(
            fixture
                .operation(
                    parent,
                    &AgentRequest {
                        id: CommandId::new(),
                        command: AgentCommand::SendMail(mail),
                    },
                )
                .unwrap(),
        );
        let next = fixture
            .store
            .claim_agent_turn(child.id, "fixture-qwen", 14)
            .unwrap()
            .unwrap();
        consume(
            &mut fixture,
            child.id,
            child.branch_id,
            next.run.lease(),
            question.item.sequence,
        );
        question
    } else {
        accepted(fixture.operation(parent, &follow).unwrap())
    };
    fixture.reopen();
    assert_eq!(
        fixture
            .store
            .implicit_answer(child.id, MailId::new())
            .unwrap(),
        (root, question.context.id)
    );
    let summary = fixture.store.mailbox_summary(child.id, ENGINE, 14).unwrap();
    assert_eq!(summary.open_questions, 1);
    assert_eq!(summary.questions[0].id, question.context.id);
    for newest_first in [false, true] {
        let items = page(
            &fixture,
            child.id,
            InboxQuery {
                newest_first,
                ..unread
            },
            ENGINE,
            14,
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].0, "Which check passed?");
    }
    // The old question is still in history.
    assert_eq!(
        page(&fixture, child.id, all(), ENGINE, 14).len(),
        if redirect { 3 } else { 2 }
    );
}

#[test]
fn inbox_reports_each_message_state_and_pages_unread_newest_first() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, actor) = running_child(&mut fixture);
    let edge = (child.id, root);
    mail(
        &mut fixture,
        actor,
        edge,
        MailKind::Update,
        None,
        "Started.",
    );
    root_reads(&mut fixture, 1_000);
    let question = mail(
        &mut fixture,
        actor,
        edge,
        MailKind::Question,
        None,
        "Keep the old API?",
    );
    mail(
        &mut fixture,
        actor,
        edge,
        MailKind::Update,
        None,
        "Tests pass.",
    );

    // The read update stays read. The idle root's turn for the rest waits
    // for the spacing after its last mail-started turn, then starts.
    let deferred = MailState::Deferred { until: 3_000 };
    assert_eq!(
        page(&fixture, root, all(), ENGINE, 2_500),
        [
            ("Started.".into(), MailState::Read),
            ("Keep the old API?".into(), deferred.clone()),
            ("Tests pass.".into(), deferred),
        ]
    );
    assert_eq!(
        page(&fixture, root, all(), ENGINE, 3_000)[1].1,
        MailState::Pending
    );
    // With the engine stopped, it waits for the user.
    let stopped = MailState::Held {
        reason: HoldReason::EngineStopped,
    };
    assert_eq!(
        page(&fixture, root, all(), MailView::STOPPED, 3_000)[2].1,
        stopped
    );

    // Unread only, newest first, and paged with `before`.
    let unread = InboxQuery {
        unread_only: true,
        newest_first: true,
        ..all()
    };
    let bodies = |items: Vec<(String, MailState)>| {
        items.into_iter().map(|(body, _)| body).collect::<Vec<_>>()
    };
    assert_eq!(
        bodies(page(&fixture, root, unread, ENGINE, 3_000)),
        ["Tests pass.", "Keep the old API?"]
    );
    assert_eq!(
        bodies(page(
            &fixture,
            root,
            InboxQuery {
                before: Some(question.item.sequence + 1),
                limit: 1,
                ..unread
            },
            ENGINE,
            3_000
        )),
        ["Keep the old API?"]
    );

    // The user's answer marks the question answered.
    let answer = mail(
        &mut fixture,
        AgentActor::User,
        (root, child.id),
        MailKind::Answer,
        Some(question.context.id),
        "Drop it.",
    );
    assert_eq!(
        page(&fixture, root, all(), ENGINE, 3_000)[1].1,
        MailState::Answered {
            answer: answer.context.id
        }
    );
    // The child reads the answer before its next model request.
    assert_eq!(
        page(&fixture, child.id, all(), ENGINE, 3_000),
        [("Drop it.".into(), MailState::Pending)]
    );
}

#[test]
fn staged_mail_waits_for_the_model_and_quiet_mail_is_queued() {
    let mut fixture = Fixture::new();
    let (root, branch) = (fixture.root, fixture.branch);
    let (child, actor) = running_child(&mut fixture);
    let update = mail(
        &mut fixture,
        actor,
        (child.id, root),
        MailKind::Update,
        None,
        "Started.",
    );
    let claim = fixture
        .store
        .claim_agent_turn(root, "fixture-qwen", 10)
        .unwrap()
        .unwrap();
    let (cursor, items) = fixture.store.pending_agent_context(root, 8).unwrap();
    let revision = fixture.store.get_branch(branch).unwrap().context_revision;
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::MarkMailDelivered {
                session_id: root,
                through: update.item.sequence,
            }),
            11,
        )
        .unwrap();
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::AppendNode {
                session_id: root,
                branch_id: branch,
                expected_revision: revision,
                id: NodeId::new(),
                payload: NodePayload::AgentMail {
                    items,
                    framing: None,
                    envelope: None,
                },
                lease: Some(claim.run.lease()),
                consume_mail: Some(MailConsumption {
                    expected_consumed: cursor.consumed,
                    through: update.item.sequence,
                }),
            }),
            11,
        )
        .unwrap();
    assert_eq!(
        page(&fixture, root, all(), ENGINE, 20),
        [("Started.".into(), MailState::Staged)]
    );
    // Mail during the live turn reaches it before its next model request.
    mail(
        &mut fixture,
        actor,
        (child.id, root),
        MailKind::Update,
        None,
        "More.",
    );
    assert_eq!(
        page(&fixture, root, all(), ENGINE, 20)[1].1,
        MailState::Pending
    );

    // A quiet note starts no turn by itself.
    run_state(&mut fixture, claim.run.lease(), RunState::Completed);
    fixture.store.settle_agent_turn(claim.run.id, 30).unwrap();
    fixture
        .store
        .send_status(
            root,
            root,
            MailEvent::Reconciled {
                tool: ToolInvocationId::new(),
                name: "bash".into(),
                succeeded: false,
            },
            "reconciled",
            40,
        )
        .unwrap()
        .expect("a note");
    assert_eq!(
        page(&fixture, root, all(), ENGINE, 50)[2].1,
        MailState::Queued
    );
}

#[test]
fn an_empty_inbox_shows_child_work_and_refreshes_on_the_first_delivery() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, actor) = running_child(&mut fixture);
    let empty = fixture.store.mailbox_summary(root, ENGINE, 10).unwrap();
    assert_eq!(empty.cursor.accepted, 0);
    assert_eq!(empty.active_agents[0].agent_id, child.id);
    assert!(empty.sent.is_empty() && empty.unread.is_empty());

    // Sending on behalf of the parent adds a quiet note to its inbox.
    let sent = mail(
        &mut fixture,
        AgentActor::User,
        (root, child.id),
        MailKind::Update,
        None,
        "Check the second file.",
    );
    let summary = fixture.store.mailbox_summary(root, ENGINE, 10).unwrap();
    assert_eq!(summary.cursor.accepted, 1);
    assert_eq!(summary.sent[0].id, sent.context.id);
    assert_eq!(summary.unread_count, 0);
    assert!(summary.held.is_none() && summary.deferred.is_none());

    mail(
        &mut fixture,
        actor,
        (child.id, root),
        MailKind::Question,
        None,
        "Which file?",
    );
    let next = fixture.store.mailbox_summary(root, ENGINE, 11).unwrap();
    assert_eq!(next.open_questions, 1);
    assert_eq!(next.questions[0].preview, "Which file?");
    assert_eq!(next.sent, summary.sent);
}

#[test]
fn summary_shows_questions_updates_holds_and_what_the_user_sent_within_2_kib() {
    let mut fixture = Fixture::new();
    let (root, branch) = (fixture.root, fixture.branch);
    let (child, actor) = running_child(&mut fixture);
    let long = "Should I keep the old API? ".repeat(200);
    mail(
        &mut fixture,
        actor,
        (child.id, root),
        MailKind::Question,
        None,
        &long,
    );
    for body in ["First update.", "Second update.", "Third update."] {
        mail(
            &mut fixture,
            actor,
            (child.id, root),
            MailKind::Update,
            None,
            body,
        );
    }
    let sent = mail(
        &mut fixture,
        AgentActor::User,
        (root, child.id),
        MailKind::Update,
        None,
        &"Use the new API. ".repeat(200),
    );
    // The user paused the root chat.
    let lease = fixture.run(root, branch);
    run_state(&mut fixture, lease, RunState::Paused);

    let summary = fixture.store.mailbox_summary(root, ENGINE, 10).unwrap();
    assert_eq!(summary.open_questions, 1);
    let [question] = summary.questions.as_slice() else {
        panic!("expected one question: {summary:?}");
    };
    assert_eq!(question.kind, MailKind::Question);
    assert_eq!(question.from_name, "Research child");
    assert!(question.preview.starts_with("Should I keep the old API?"));
    assert!(question.preview.chars().count() <= MailboxSummary::PREVIEW + 3);
    assert_eq!(summary.unread_count, 4);
    assert_eq!(
        summary
            .unread
            .iter()
            .map(|line| line.preview.as_str())
            .collect::<Vec<_>>(),
        ["Third update.", "Second update."]
    );
    assert_eq!(
        summary.held,
        Some(MailHold {
            reason: HoldReason::UserPaused,
            messages: 4,
            detail: None,
        })
    );
    assert_eq!(summary.deferred, None);
    let [line] = summary.sent.as_slice() else {
        panic!("expected the user's message: {summary:?}");
    };
    assert_eq!(
        (line.id, line.origin, line.to_name.as_str(), line.read),
        (
            sent.context.id,
            AgentMailOrigin::User,
            "Research child",
            false
        )
    );
    let bytes = serde_json::to_vec(&summary).unwrap().len();
    assert!(bytes <= 2_560, "{bytes} bytes");

    // The attached child sees the same message from its side.
    let child_view = fixture.store.mailbox_summary(child.id, ENGINE, 10).unwrap();
    assert_eq!(
        child_view.sent.first().map(|line| line.id),
        Some(sent.context.id)
    );
    assert!(child_view.unread.is_empty(), "{child_view:?}");
    // What the user wrote stays in the summary past the window while it is
    // unread.
    let later = fixture
        .store
        .mailbox_summary(root, ENGINE, 10 + 6 * 60 * 1_000)
        .unwrap();
    assert_eq!(later.sent.len(), 1);
}

#[test]
fn a_held_tool_call_names_its_command_and_badges_count_mail() {
    let mut fixture = Fixture::new();
    let (root, branch) = (fixture.root, fixture.branch);
    let (child, actor) = running_child(&mut fixture);
    let lease = fixture.run(root, branch);
    tool_call(
        &mut fixture,
        lease,
        "bash",
        serde_json::json!({"command": "cargo build"}),
        EffectKind::Mutating,
    );
    // Blocking the turn leaves the started call's outcome unknown.
    run_state(&mut fixture, lease, RunState::Blocked);
    mail(
        &mut fixture,
        actor,
        (child.id, root),
        MailKind::Question,
        None,
        "Which file?",
    );
    let summary = fixture.store.mailbox_summary(root, ENGINE, 10).unwrap();
    assert_eq!(
        summary.held,
        Some(MailHold {
            reason: HoldReason::UnknownEffect,
            messages: 1,
            detail: Some("bash `cargo build`".into()),
        })
    );
    assert_eq!(
        fixture.store.mail_badges(root, ENGINE, 10).unwrap(),
        Some(MailBadges {
            held: 1,
            open_questions: 1,
            deferred: 0,
            mail_turns: 0,
        })
    );
    assert_eq!(
        fixture.store.mail_badges(child.id, ENGINE, 10).unwrap(),
        None
    );
}

/// Esc during a command pauses the root and leaves the command's outcome
/// unknown. Resuming is refused until the user reconciles that call, so held
/// mail names reconciliation, not a resume that would fail.
#[test]
fn a_root_stopped_during_a_command_holds_mail_until_it_is_reconciled() {
    let mut fixture = Fixture::new();
    let (root, branch) = (fixture.root, fixture.branch);
    let (child, actor) = running_child(&mut fixture);
    let lease = fixture.run(root, branch);
    tool_call(
        &mut fixture,
        lease,
        "bash",
        serde_json::json!({"command": "cargo build"}),
        EffectKind::Mutating,
    );
    fixture
        .store
        .execute(&CommandRequest::new(Command::RequestRunPause { lease }), 9)
        .unwrap();
    run_state(&mut fixture, lease, RunState::Blocked);
    let question = mail(
        &mut fixture,
        actor,
        (child.id, root),
        MailKind::Question,
        None,
        "Which file?",
    );
    let receipt = question.delivery.as_ref().expect("a decision");
    assert_eq!(
        receipt.decision,
        DeliveryDecision::Held {
            reason: HoldReason::UnknownEffect
        }
    );
    assert!(receipt.text.contains("reconcile"), "{}", receipt.text);
    let summary = fixture.store.mailbox_summary(root, ENGINE, 10).unwrap();
    assert_eq!(
        summary.held,
        Some(MailHold {
            reason: HoldReason::UnknownEffect,
            messages: 1,
            detail: Some("bash `cargo build`".into()),
        })
    );
    assert_eq!(
        page(&fixture, root, all(), ENGINE, 10),
        [(
            "Which file?".to_owned(),
            MailState::Held {
                reason: HoldReason::UnknownEffect
            }
        )]
    );
    // With one-turn answers on, the paused root answers instead of holding.
    let one_turn = MailView::running(PausedRootMail::OneTurn);
    assert_eq!(
        fixture
            .store
            .mailbox_summary(root, one_turn, 10)
            .unwrap()
            .held,
        None
    );
}

#[test]
fn picker_cards_refresh_mail_and_agent_state_between_reads() {
    fn check(store: &Store, id: SessionId, now: TimestampMs) -> SessionCard {
        let (card, goal) = store.picker_card(id, ENGINE, now).unwrap();
        assert!(goal.is_none());
        let mut expected = store.session_card(id).unwrap();
        expected.mail = store.mail_badges(id, ENGINE, now).unwrap();
        assert_eq!(card, expected);
        card
    }

    let mut fixture = Fixture::new();
    let root = fixture.root;
    // The first card predates activation of the agent tables.
    assert_eq!(check(&fixture.store, root, 1).mail, None);
    let (child, actor) = running_child(&mut fixture);
    assert!(check(&fixture.store, child.id, 2).agent.is_some());
    assert_eq!(check(&fixture.store, root, 2).mail, None);

    mail(
        &mut fixture,
        actor,
        (child.id, root),
        MailKind::Question,
        None,
        "Which file?",
    );
    assert_eq!(
        check(&fixture.store, root, 10).mail.unwrap().open_questions,
        1
    );
    assert_eq!(check(&fixture.store, child.id, 10).mail, None);
    root_reads(&mut fixture, 1_000);
    assert_eq!(
        check(&fixture.store, root, 1_001).mail.unwrap().mail_turns,
        1
    );
}

#[test]
fn a_picker_card_without_mail_still_validates_its_session() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let _ = running_child(&mut fixture);
    assert!(matches!(
        fixture.store.picker_card(SessionId::new(), ENGINE, 10),
        Err(StoreError::NotFound {
            kind: "session",
            ..
        })
    ));
    assert_eq!(
        fixture.store.picker_card(root, ENGINE, 10).unwrap().0.mail,
        None
    );

    // A saved row with invalid content cannot be treated as an absent card.
    let db = rusqlite::Connection::open(&fixture.path).unwrap();
    assert_eq!(
        db.execute(
            "UPDATE sessions SET record = '{}' WHERE id = ?1",
            [root.to_string()],
        )
        .unwrap(),
        1
    );
    assert!(matches!(
        fixture.store.picker_card(root, ENGINE, 11),
        Err(StoreError::Serialization(_))
    ));
}

#[test]
fn badge_probes_see_the_first_message_and_do_not_reuse_another_chats_counts() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, actor) = running_child(&mut fixture);
    assert_eq!(fixture.store.mail_badges(root, ENGINE, 10).unwrap(), None);
    assert!(matches!(
        fixture.store.mail_badges(SessionId::new(), ENGINE, 10),
        Err(StoreError::NotFound {
            kind: "session",
            ..
        })
    ));
    mail(
        &mut fixture,
        actor,
        (child.id, root),
        MailKind::Question,
        None,
        "Which file?",
    );
    let badges = fixture
        .store
        .mail_badges(root, ENGINE, 10)
        .unwrap()
        .unwrap();
    assert_eq!(badges.open_questions, 1);
    assert_eq!(badges.mail_turns, 0);
    assert_eq!(
        fixture.store.mail_badges(child.id, ENGINE, 10).unwrap(),
        None
    );
    root_reads(&mut fixture, 1_000);
    let badges = fixture
        .store
        .mail_badges(root, ENGINE, 1_001)
        .unwrap()
        .unwrap();
    assert_eq!(badges.mail_turns, 1);
    assert_eq!(
        fixture.store.mail_badges(child.id, ENGINE, 1_001).unwrap(),
        None
    );
}

#[test]
fn badges_count_deferred_mail_and_turns_mail_started_since_the_user_wrote() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, actor) = running_child(&mut fixture);
    mail(
        &mut fixture,
        actor,
        (child.id, root),
        MailKind::Update,
        None,
        "One.",
    );
    root_reads(&mut fixture, 1_000);
    mail(
        &mut fixture,
        actor,
        (child.id, root),
        MailKind::Update,
        None,
        "Two.",
    );
    mail(
        &mut fixture,
        actor,
        (child.id, root),
        MailKind::Update,
        None,
        "Three.",
    );
    assert_eq!(
        fixture.store.mail_badges(root, ENGINE, 2_000).unwrap(),
        Some(MailBadges {
            held: 0,
            open_questions: 0,
            deferred: 2,
            mail_turns: 1,
        })
    );
    let summary = fixture.store.mailbox_summary(root, ENGINE, 2_000).unwrap();
    assert_eq!(
        summary.deferred,
        Some(MailDeferral {
            until: 3_000,
            senders: vec!["Research child".into()],
        })
    );
    root_reads(&mut fixture, 3_000);
    assert_eq!(
        fixture.store.mail_badges(root, ENGINE, 3_500).unwrap(),
        Some(MailBadges {
            mail_turns: 2,
            ..MailBadges::default()
        })
    );
    // Only mail turns strictly later than the user message count.
    // The second turn started in the same millisecond as this message.
    let branch = fixture.branch;
    let revision = fixture.store.get_branch(branch).unwrap().context_revision;
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::AppendNode {
                session_id: root,
                branch_id: branch,
                expected_revision: revision,
                id: NodeId::new(),
                payload: NodePayload::Message(Message::text(Role::User, "Carry on.")),
                lease: None,
                consume_mail: None,
            }),
            3_000,
        )
        .unwrap();
    assert_eq!(
        fixture.store.mail_badges(root, ENGINE, 4_500).unwrap(),
        None
    );
    // Mail that starts a turn after it counts again.
    mail(
        &mut fixture,
        actor,
        (child.id, root),
        MailKind::Update,
        None,
        "Four.",
    );
    root_reads(&mut fixture, 5_000);
    assert_eq!(
        fixture.store.mail_badges(root, ENGINE, 5_500).unwrap(),
        Some(MailBadges {
            mail_turns: 1,
            ..MailBadges::default()
        })
    );
}

#[test]
fn a_malformed_user_timestamp_cannot_silently_hide_a_mail_badge() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let branch = fixture.branch;
    let first = NodeId::new();
    let second = NodeId::new();
    for (id, at) in [(first, 10), (second, 20)] {
        let expected_revision = fixture.store.get_branch(branch).unwrap().context_revision;
        fixture
            .store
            .execute(
                &CommandRequest::new(Command::AppendNode {
                    session_id: root,
                    branch_id: branch,
                    expected_revision,
                    id,
                    payload: NodePayload::Message(Message::text(Role::User, "Continue.")),
                    lease: None,
                    consume_mail: None,
                }),
                at,
            )
            .unwrap();
    }
    let (child, actor) = running_child(&mut fixture);
    mail(
        &mut fixture,
        actor,
        (child.id, root),
        MailKind::Update,
        None,
        "Ready.",
    );
    root_reads(&mut fixture, 1_000);
    assert_eq!(
        fixture
            .store
            .mail_badges(root, ENGINE, 1_100)
            .unwrap()
            .unwrap()
            .mail_turns,
        1
    );
    let db = rusqlite::Connection::open(&fixture.path).unwrap();
    // Inject damage that a normal journal write cannot produce.
    db.execute_batch("DROP TRIGGER nodes_no_update").unwrap();
    assert_eq!(
        db.execute(
            "UPDATE nodes SET record=json_set(record, '$.created_at', 'wrong') WHERE id=?1",
            [second.to_string()],
        )
        .unwrap(),
        1
    );
    assert!(matches!(
        fixture.store.mail_badges(root, ENGINE, 1_200),
        Err(StoreError::Database(rusqlite::Error::InvalidColumnType(..)))
    ));
    assert!(matches!(
        fixture.store.picker_card(root, ENGINE, 1_200),
        Err(StoreError::Database(rusqlite::Error::InvalidColumnType(..)))
    ));
}

#[test]
fn finished_agent_notes_leave_the_summary_but_keep_explicit_questions() {
    for state in [AgentState::Failed, AgentState::Complete] {
        let mut fixture = Fixture::new();
        let root = fixture.root;
        let (child, actor) = running_child(&mut fixture);
        let AgentActor::Session { lease, .. } = actor else {
            unreachable!()
        };
        run_state(&mut fixture, lease, RunState::Completed);
        let current = fixture.store.get_agent(child.id).unwrap();
        fixture
            .operation(AgentActor::Controller, &change(&current, state))
            .unwrap();
        fixture.store.settle_agent_turn(lease.run_id, 13).unwrap();
        let note = mail(
            &mut fixture,
            AgentActor::User,
            (root, child.id),
            MailKind::Update,
            None,
            "Carry on.",
        );
        let recent = fixture.store.mailbox_summary(root, ENGINE, 20).unwrap();
        assert_eq!(recent.sent[0].id, note.context.id);
        fixture.reopen();
        assert!(!fixture.store.agent_wake_pending(child.id).unwrap());
        let later = 360_000;
        for id in [root, child.id] {
            let summary = fixture.store.mailbox_summary(id, ENGINE, later).unwrap();
            assert!(summary.sent.is_empty());
        }
        let cursor = fixture.store.mailbox_cursor(child.id).unwrap();
        assert_eq!((cursor.accepted, cursor.read), (1, 0));
        assert_eq!(
            page(&fixture, child.id, all(), ENGINE, later)[0].0,
            "Carry on."
        );
        let question = mail(
            &mut fixture,
            AgentActor::User,
            (root, child.id),
            MailKind::Question,
            None,
            "What was the result?",
        );
        let summary = fixture.store.mailbox_summary(root, ENGINE, later).unwrap();
        assert_eq!(summary.sent.len(), 1);
        assert_eq!(summary.sent[0].id, question.context.id);
        assert!(!summary.sent[0].read);
    }
}

#[test]
fn unread_mail_to_a_cancelled_agent_is_reported_undelivered() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    mail(
        &mut fixture,
        AgentActor::User,
        (root, child.id),
        MailKind::Question,
        None,
        "Which grammar?",
    );
    mail(
        &mut fixture,
        AgentActor::User,
        (root, child.id),
        MailKind::Update,
        None,
        "Use the new API.",
    );
    // Long after the user wrote, the unread message still shows as sent.
    let before = fixture
        .store
        .mailbox_summary(root, ENGINE, 900_000)
        .unwrap();
    assert_eq!(
        before
            .sent
            .iter()
            .map(|line| (line.preview.as_str(), line.read, line.undelivered))
            .collect::<Vec<_>>(),
        [
            ("Use the new API.", false, None),
            ("Which grammar?", false, None)
        ]
    );

    let cancelled_at = 1_000_000;
    fixture
        .store
        .execute_agent(
            &change(&child, AgentState::Cancelled),
            AgentActor::User,
            &fixture.policy,
            &fixture.blobs,
            cancelled_at,
        )
        .unwrap();
    let cancelled = MailState::Undelivered {
        cause: UndeliveredCause::Cancelled,
    };
    assert_eq!(
        page(&fixture, child.id, all(), ENGINE, cancelled_at),
        [
            ("Which grammar?".into(), cancelled.clone()),
            ("Use the new API.".into(), cancelled.clone()),
        ]
    );
    assert!(!cancelled.unread());
    // The parent's pending area says so for a few minutes after the
    // cancellation, then drops the lines.
    let summary = fixture
        .store
        .mailbox_summary(root, ENGINE, cancelled_at + 60_000)
        .unwrap();
    assert_eq!(
        summary
            .sent
            .iter()
            .map(|line| (line.preview.as_str(), line.read, line.undelivered))
            .collect::<Vec<_>>(),
        [
            ("Use the new API.", false, Some(UndeliveredCause::Cancelled)),
            ("Which grammar?", false, Some(UndeliveredCause::Cancelled)),
        ]
    );
    assert!(
        fixture
            .store
            .mailbox_summary(root, ENGINE, cancelled_at + 6 * 60 * 1_000)
            .unwrap()
            .sent
            .is_empty()
    );
    // The cancelled agent owes nothing and holds nothing.
    let own = fixture
        .store
        .mailbox_summary(child.id, ENGINE, cancelled_at)
        .unwrap();
    assert_eq!((own.open_questions, &own.held), (0, &None), "{own:?}");
    assert_eq!(
        fixture
            .store
            .mail_badges(child.id, ENGINE, cancelled_at)
            .unwrap(),
        None
    );
}

#[test]
fn unread_mail_to_a_deleted_chat_is_reported_undelivered() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    mail(
        &mut fixture,
        AgentActor::User,
        (root, child.id),
        MailKind::Update,
        None,
        "Use the new API.",
    );
    let chat = fixture.store.get_session(root).unwrap();
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::ArchiveSession {
                session_id: root,
                expected_revision: chat.metadata_revision,
            }),
            50,
        )
        .unwrap();
    assert_eq!(
        page(&fixture, child.id, all(), ENGINE, 60),
        [(
            "Use the new API.".into(),
            MailState::Undelivered {
                cause: UndeliveredCause::Deleted
            }
        )]
    );
}

#[test]
fn unread_inbox_pages_keep_the_questions_a_chat_owes_after_it_read_them() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, actor) = running_child(&mut fixture);
    let question = mail(
        &mut fixture,
        actor,
        (child.id, root),
        MailKind::Question,
        None,
        "Keep the old API?",
    );
    mail(
        &mut fixture,
        actor,
        (child.id, root),
        MailKind::Update,
        None,
        "Started.",
    );
    // The root's mail-started turn reads both without answering.
    root_reads(&mut fixture, 1_000);
    let unread = InboxQuery {
        unread_only: true,
        newest_first: true,
        ..all()
    };
    assert_eq!(
        page(&fixture, root, unread, ENGINE, 2_000),
        [("Keep the old API?".into(), MailState::Read)]
    );
    mail(
        &mut fixture,
        actor,
        (child.id, root),
        MailKind::Update,
        None,
        "Tests pass.",
    );
    assert_eq!(
        page(&fixture, root, unread, ENGINE, 2_000)
            .into_iter()
            .map(|(body, _)| body)
            .collect::<Vec<_>>(),
        ["Tests pass.", "Keep the old API?"]
    );
    // Once answered, it is no longer listed. The root's quiet copy of the
    // answer the user sent as it is.
    mail(
        &mut fixture,
        AgentActor::User,
        (root, child.id),
        MailKind::Answer,
        Some(question.context.id),
        "Keep it.",
    );
    let bodies = page(&fixture, root, unread, ENGINE, 2_000)
        .into_iter()
        .map(|(body, _)| body)
        .collect::<Vec<_>>();
    assert_eq!(bodies.len(), 2, "{bodies:?}");
    assert!(bodies[0].ends_with("\nKeep it."), "{bodies:?}");
    assert_eq!(bodies[1], "Tests pass.");
}

#[test]
fn moving_a_finished_worktree_preserves_the_parents_pending_question() {
    let mut f = Fixture::new();
    let root = f.root;
    let mut request = child_request(root);
    let AgentCommand::Spawn(spec) = &mut request.command else {
        unreachable!()
    };
    spec.workspace = AgentWorkspace::Worktree {
        directory: "/state/worktrees/review".into(),
        branch: "quip/review".into(),
        base_commit: "a".repeat(40),
    };
    let child = spec.id;
    f.operation(AgentActor::User, &request).unwrap();
    let lease = f
        .store
        .claim_agent_turn(child, "fixture-qwen", 2)
        .unwrap()
        .unwrap()
        .run
        .lease();
    run_state(&mut f, lease, RunState::Completed);
    let running = f.store.get_agent(child).unwrap();
    f.operation(
        AgentActor::Controller,
        &change(&running, AgentState::Complete),
    )
    .unwrap();
    f.store.settle_agent_turn(lease.run_id, 10).unwrap();
    let done = f.store.get_agent(child).unwrap();
    let parent = AgentActor::Session {
        id: root,
        lease: f.run(root, f.branch),
    };
    let AgentCommand::SendMail(mail) =
        send(root, child, MailKind::Question, None, "What did you find?").command
    else {
        unreachable!()
    };
    let question = accepted(
        f.operation(
            parent,
            &AgentRequest {
                id: CommandId::new(),
                command: AgentCommand::FollowUp {
                    id: child,
                    mail: Some(mail),
                },
            },
        )
        .unwrap(),
    );
    assert!(f.store.agent_wake_pending(child).unwrap());
    f.store
        .rewrite_cwd_prefix("/state".as_ref(), "/moved".as_ref(), 12)
        .unwrap();
    f.reopen();
    let moved = f.store.get_agent(child).unwrap();
    assert!(moved.revision > done.revision);
    assert_eq!(moved.assignment_event, done.assignment_event);
    assert!(f.store.agent_wake_pending(child).unwrap());
    assert_eq!(
        f.store.implicit_answer(child, MailId::new()).unwrap(),
        (root, question.context.id)
    );
    let claim = f
        .store
        .claim_agent_turn(child, "fixture-qwen", 14)
        .unwrap()
        .unwrap();
    assert!(claim.answer.is_some());
    assert_eq!(f.store.get_agent(child).unwrap(), moved);
}

fn detach_for_summary(
    f: &mut Fixture,
    lease: RunLease,
    started_at: TimestampMs,
    arguments: serde_json::Value,
) -> JobId {
    let tool = tool_call(f, lease, "bash", arguments, EffectKind::Unknown);
    let mut job = jobs::job(f, lease, tool);
    job.command = "Monitor · private-label".into();
    job.started_at = started_at;
    job.timeout_at = started_at + 120_000;
    // Allow the fixture to place a monitor beyond the normal preview window.
    let limits = quip_store::JobLimits {
        per_session: 6,
        ..Default::default()
    };
    assert!(f.store.record_job(&job, limits, 10).unwrap());
    settle_wait_call(f, lease, tool);
    job.id
}

#[test]
fn monitor_progress_prefers_the_oldest_schedule_even_beyond_the_job_previews() {
    use serde_json::json;

    let mut f = Fixture::new();
    let root = f.root;
    let summary = |f: &Fixture| f.store.mailbox_summary(root, ENGINE, 30).unwrap();
    let lease = f.run(root, f.branch);
    detach_for_summary(
        &mut f,
        lease,
        3,
        json!({"command":"Monitor · private-label"}),
    );
    let empty = summary(&f);
    let wire = serde_json::to_value(&empty).unwrap();
    assert!(wire.get("monitor").is_none());
    assert!(wire.get("monitor_readings").is_none());
    assert_eq!(
        serde_json::from_value::<MailboxSummary>(wire).unwrap(),
        empty
    );

    let stream = detach_for_summary(
        &mut f,
        lease,
        4,
        json!({"command":"private-stream","monitor":"private-label"}),
    );
    for command in ["build", "test"] {
        detach_for_summary(&mut f, lease, 4, json!({"command":command}));
    }
    let schedule = json!({"command":"private-check","monitor":"private-label","every_seconds":60});
    let first = detach_for_summary(&mut f, lease, 5, schedule.clone());
    let second = detach_for_summary(&mut f, lease, 6, schedule);
    run_state(&mut f, lease, RunState::Completed);
    let before = summary(&f);
    assert_eq!(before.running_jobs, 6);
    assert_eq!(before.jobs.len(), 4);
    assert!(!before.jobs.iter().any(|job| job.id == first));
    assert_eq!(before.monitor.unwrap().last_reading_at, None);
    for (job, now) in [(first, 12), (stream, 13)] {
        assert!(
            f.store
                .quiet_monitor_event(job, 4, "private-label", "private-reading", now)
                .unwrap()
        );
    }
    f.reopen();
    let progress = summary(&f).monitor.unwrap();
    assert_eq!(
        serde_json::to_value(progress).unwrap(),
        json!({"job":first, "count":3, "started_at":5, "timeout_at":120_005,
               "every_seconds":60, "last_reading_at":12})
    );
    let end = |f: &mut Fixture, id| {
        let reason = "ended".into();
        f.store
            .end_job(id, &quip_store::JobEnding::Lost { reason }, 20)
            .unwrap()
            .unwrap();
    };
    end(&mut f, first);
    let next = summary(&f).monitor.unwrap();
    assert_eq!(
        (next.job, next.count, next.last_reading_at),
        (second, 2, None)
    );
    end(&mut f, second);
    let live = summary(&f).monitor.unwrap();
    assert_eq!(
        (live.job, live.count, live.every_seconds),
        (stream, 1, None)
    );
    assert_eq!(live.last_reading_at, Some(13));
    end(&mut f, stream);
    let after = summary(&f);
    assert!(after.monitor.is_none());
    assert_eq!(after.running_jobs, 3);
    assert_eq!(after.monitor_readings.len(), 2);
}

#[test]
fn pending_monitor_readings_show_only_recent_observations_until_consumed() {
    let mut f = Fixture::new();
    let root = f.root;
    let lease = f.run(root, f.branch);
    let job = detach_for_summary(
        &mut f,
        lease,
        3,
        serde_json::json!({"command":"private-command","monitor":"traffic"}),
    );
    run_state(&mut f, lease, RunState::Completed);
    for offset in 1..=121 {
        assert!(
            f.store
                .quiet_monitor_event(job, offset, "traffic", "ok", offset + 20)
                .unwrap()
        );
    }
    assert!(
        f.store
            .quiet_monitor_event(job, 121, "traffic", "retry", 142)
            .unwrap()
    );
    f.reopen();
    assert!(!f.store.agent_wake_pending(root).unwrap());
    let quiet = f.store.mailbox_summary(root, ENGINE, 143).unwrap();
    assert_eq!(quiet.monitor.unwrap().last_reading_at, Some(141));
    assert_eq!(quiet.unread_count, 0);
    let items = quiet.monitor_readings;
    assert_eq!(items.len(), 120);
    for (reading, offset) in items.iter().zip(2..=121) {
        assert_eq!((reading.job, reading.offset), (job, offset));
        assert_eq!(reading.accepted_at, offset + 20);
        assert_eq!(reading.body, "Monitor event: ok · traffic");
    }
    let mail = f.store.read_agent_inbox(root, 120, 1).unwrap();
    assert_eq!(items.last().unwrap().id, mail[0].item.mail.id);

    let fake = ExternalMailRequest {
        session_id: root,
        sender: "outside".into(),
        message_id: uuid::Uuid::now_v7(),
        expects_reply: false,
        scheduled_wake: false,
        body: "Monitor event: private-text · traffic".into(),
    };
    assert!(matches!(
        f.store.deliver_external(&fake, &f.policy, 144).unwrap(),
        ExternalMailOutcome::Accepted(_)
    ));
    assert!(
        f.store
            .monitor_event(job, 122, "traffic", "changed", 145)
            .unwrap()
    );
    let pending = f.store.mailbox_summary(root, ENGINE, 146).unwrap();
    assert_eq!(pending.monitor_readings.len(), 120);
    assert_eq!(pending.monitor_readings[..119], items[1..]);
    assert_eq!(pending.monitor_readings[119].offset, 122);
    assert_eq!(pending.monitor.unwrap().last_reading_at, Some(145));
    root_reads(&mut f, 147);
    let consumed = f.store.mailbox_summary(root, ENGINE, 148).unwrap();
    assert!(consumed.monitor_readings.is_empty());
    assert_eq!(consumed.monitor.unwrap().last_reading_at, Some(145));
}
