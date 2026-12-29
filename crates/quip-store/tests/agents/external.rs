//! External mail (gent-host): one message from outside Quip accepted into
//! one chat as waking mail, with a durable receipt that a resend repeats.

use super::*;
use quip_store::{AgentClaim, MailView, external_mail_id};

const ENGINE: MailView = MailView::running(PausedRootMail::Hold);
const ENGINE_ONE_TURN: MailView = MailView::running(PausedRootMail::OneTurn);
const LABEL: &str = "gent:alice@anza";

fn request(session_id: SessionId, message_id: uuid::Uuid, body: &str) -> ExternalMailRequest {
    ExternalMailRequest {
        session_id,
        sender: LABEL.into(),
        message_id,
        expects_reply: true,
        scheduled_wake: false,
        body: body.into(),
    }
}

fn deliver(fixture: &mut Fixture, request: &ExternalMailRequest, now: u64) -> ExternalMailOutcome {
    fixture
        .store
        .deliver_external(request, &fixture.policy, now)
        .unwrap()
}

fn receipt(outcome: ExternalMailOutcome) -> ExternalMailReceipt {
    let ExternalMailOutcome::Accepted(receipt) = outcome else {
        panic!("expected a receipt, got {outcome:?}");
    };
    receipt
}

fn refusal(outcome: ExternalMailOutcome) -> ExternalMailRefusal {
    let ExternalMailOutcome::Refused { refusal, .. } = outcome else {
        panic!("expected a refusal, got {outcome:?}");
    };
    refusal
}

#[test]
fn external_mail_wakes_an_idle_chat_as_mail_from_its_sender() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    assert_eq!(version(&fixture), 1);
    let message = uuid::Uuid::now_v7();
    let accepted = receipt(deliver(
        &mut fixture,
        &request(root, message, "Hello from Gent."),
        10,
    ));
    // The first delivery takes the journal through the agent steps lazily.
    assert_eq!(version(&fixture), 16);
    assert_eq!(accepted.disposition, ExternalDisposition::StartedTurn);
    assert_eq!(accepted.mail_id, external_mail_id(root, message));
    assert_eq!((accepted.session_id, accepted.message_id), (root, message));
    assert_eq!(accepted.accepted_at, 10);
    assert!(!accepted.duplicate);
    assert_eq!(accepted.reason, None);
    assert_eq!(accepted.run_id, None);
    // The text is for the local host; it never names the chat.
    assert_eq!(
        accepted.text,
        "Delivered; the chat starts a turn to read it."
    );
    assert_eq!(accepted.state, Some(MailState::Pending));

    let inbox = fixture.store.read_agent_inbox(root, 0, 10).unwrap();
    assert_eq!(inbox.len(), 1);
    let mail = &inbox[0].item.mail;
    assert_eq!(
        (mail.from, mail.to, mail.kind),
        (root, root, MailKind::Update)
    );
    assert_eq!(mail.body, "Hello from Gent.");
    assert!(mail.attachments.is_empty());
    let context = inbox[0].context.as_ref().unwrap();
    assert_eq!(context.origin, AgentMailOrigin::External);
    assert!(!context.quiet);
    assert_eq!(
        context.external,
        Some(ExternalMail {
            label: LABEL.into(),
            message_id: message,
            expects_reply: true,
        })
    );
    // A long bash call does not detach for it: the reply goes out through
    // the delivering service, not through agent mail the call would block.
    assert!(!fixture.store.reply_needed_mail(root).unwrap());

    // The scheduler's claim starts a turn with no user message for it.
    let claim = fixture
        .store
        .try_claim_agent_turn_with(root, "fixture-qwen", PausedRootMail::Hold, 11)
        .unwrap();
    let AgentClaim::Started(claim) = claim else {
        panic!("expected a mail-started turn, got {claim:?}");
    };
    assert_eq!(
        claim.trigger,
        AgentTurnTrigger::Mailbox {
            sequence: 1,
            mail: Some(accepted.mail_id),
        }
    );
    assert_eq!(
        fixture
            .store
            .external_mail_run(root, accepted.mail_id)
            .unwrap(),
        Some(claim.run.id)
    );
    // A resend after the turn started names that run.
    let again = receipt(deliver(
        &mut fixture,
        &request(root, message, "Hello from Gent."),
        12,
    ));
    assert!(again.duplicate);
    assert_eq!(again.disposition, ExternalDisposition::StartedTurn);
    assert_eq!(again.run_id, Some(claim.run.id));
    // Its state is where the mail stands now: the started turn has it.
    assert_eq!(again.state, Some(MailState::Pending));
    let (cursor, items) = fixture.store.pending_agent_context(root, 8).unwrap();
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::MarkMailDelivered {
                session_id: root,
                through: cursor.accepted,
            }),
            13,
        )
        .unwrap();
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
                payload: NodePayload::AgentMail {
                    items,
                    framing: None,
                    envelope: None,
                },
                lease: Some(claim.run.lease()),
                consume_mail: Some(MailConsumption {
                    expected_consumed: cursor.consumed,
                    through: cursor.accepted,
                }),
            }),
            13,
        )
        .unwrap();
    let staged = receipt(deliver(
        &mut fixture,
        &request(root, message, "Hello from Gent."),
        14,
    ));
    assert_eq!(staged.state, Some(MailState::Staged));
    assert_eq!(
        fixture
            .store
            .external_mail_state(root, accepted.mail_id, ENGINE, 14)
            .unwrap(),
        Some(MailState::Staged)
    );
}

#[test]
fn first_acceptance_fixes_scheduled_wake_across_retries_and_restarts() {
    for scheduled in [false, true] {
        let mut fixture = Fixture::new();
        let root = fixture.root;
        let branch = fixture.branch;
        let lease = fixture.run(root, branch);
        let mut wake = request(root, uuid::Uuid::now_v7(), "Review the board.");
        wake.scheduled_wake = scheduled;
        let first = receipt(deliver(&mut fixture, &wake, 10));
        assert_eq!(first.run_id, Some(lease.run_id));
        assert_eq!(
            fixture
                .store
                .has_scheduled_wake(root, lease.run_id)
                .unwrap(),
            scheduled
        );
        let head = fixture.store.last_event_sequence().unwrap();

        fixture.reopen();
        wake.scheduled_wake = !scheduled;
        let retry = receipt(deliver(&mut fixture, &wake, 20));
        assert_eq!(
            retry,
            ExternalMailReceipt {
                duplicate: true,
                ..first
            }
        );
        assert_eq!(fixture.store.last_event_sequence().unwrap(), head);
        let inbox = fixture.store.read_agent_inbox(root, 0, 10).unwrap();
        assert_eq!(inbox.len(), 1);
        let context = inbox[0].context.as_ref().unwrap();
        assert_eq!(context.scheduled_wake, scheduled);
        assert_eq!(context.external_run, Some(lease.run_id));
        assert!(
            !fixture
                .store
                .has_scheduled_wake(root, RunId::new())
                .unwrap()
        );
        assert_eq!(
            fixture
                .store
                .has_scheduled_wake(root, lease.run_id)
                .unwrap(),
            scheduled
        );
        assert!(!fixture.store.reply_needed_mail(root).unwrap());

        consume(&mut fixture, root, branch, lease, 1);
        assert!(
            !fixture
                .store
                .has_scheduled_wake(root, lease.run_id)
                .unwrap()
        );
    }
}

#[test]
fn a_resend_repeats_the_receipt_and_other_content_conflicts() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let message = uuid::Uuid::now_v7();
    let original = request(root, message, "Exactly these bytes.\n");
    let first = receipt(deliver(&mut fixture, &original, 10));
    let head = fixture.store.last_event_sequence().unwrap();

    let resent = receipt(deliver(&mut fixture, &original, 20));
    assert_eq!(
        resent,
        ExternalMailReceipt {
            duplicate: true,
            ..first.clone()
        }
    );
    // A receipt survives reopening the journal.
    fixture.reopen();
    let reopened = receipt(deliver(&mut fixture, &original, 30));
    assert_eq!(reopened, resent);

    let mut other_body = original.clone();
    other_body.body = "Exactly these bytes.".into();
    let mut other_label = original.clone();
    other_label.sender = "gent:mallory".into();
    let mut other_flag = original.clone();
    other_flag.expects_reply = false;
    for changed in [other_body, other_label, other_flag] {
        assert_eq!(
            refusal(deliver(&mut fixture, &changed, 40)),
            ExternalMailRefusal::Conflict
        );
    }
    assert_eq!(fixture.store.last_event_sequence().unwrap(), head);
    assert_eq!(
        fixture.store.read_agent_inbox(root, 0, 10).unwrap().len(),
        1
    );

    // The same sender id to another chat is another delivery.
    let other = SessionId::new();
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::CreateSession {
                id: other,
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: "/tmp".into(),
                name: "Other chat".into(),
                environment: None,
                tools: None,
            }),
            50,
        )
        .unwrap();
    let elsewhere = receipt(deliver(
        &mut fixture,
        &request(other, message, "Exactly these bytes.\n"),
        60,
    ));
    assert!(!elsewhere.duplicate);
    assert_ne!(elsewhere.mail_id, first.mail_id);
    // Even a chat that received the same external ID cannot read our copy.
    let foreign = fixture.store.read_agent_mail(other, &[first.mail_id]);
    assert!(
        foreign
            .unwrap_err()
            .to_string()
            .contains("is not a message you sent or received")
    );
    assert_eq!(
        fixture.store.read_agent_inbox(root, 0, 10).unwrap().len(),
        1
    );
}

#[test]
fn refusals_name_the_cause_and_change_nothing() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let unknown = SessionId::new();
    assert_eq!(
        refusal(deliver(
            &mut fixture,
            &request(unknown, uuid::Uuid::now_v7(), "Hi."),
            5
        )),
        ExternalMailRefusal::NotFound
    );
    let mut bad = request(root, uuid::Uuid::now_v7(), "Hi.");
    bad.sender = "bidi\u{202e}label".into();
    assert_eq!(
        refusal(deliver(&mut fixture, &bad, 5)),
        ExternalMailRefusal::Invalid
    );
    let nil = request(root, uuid::Uuid::nil(), "Hi.");
    assert_eq!(
        refusal(deliver(&mut fixture, &nil, 5)),
        ExternalMailRefusal::Invalid
    );
    let empty = request(root, uuid::Uuid::now_v7(), " \n");
    assert_eq!(
        refusal(deliver(&mut fixture, &empty, 5)),
        ExternalMailRefusal::Invalid
    );
    // Nothing above activated the agent steps.
    assert_eq!(version(&fixture), 1);

    // A full mailbox refuses more.
    fixture.policy.max_pending_mail = NonZeroU16::new(2).unwrap();
    for _ in 0..2 {
        receipt(deliver(
            &mut fixture,
            &request(root, uuid::Uuid::now_v7(), "Hi."),
            6,
        ));
    }
    assert_eq!(
        refusal(deliver(
            &mut fixture,
            &request(root, uuid::Uuid::now_v7(), "Hi."),
            7
        )),
        ExternalMailRefusal::MailboxFull
    );
    fixture.policy.max_pending_mail = NonZeroU16::new(256).unwrap();

    // A cancelled agent refuses, and so does a deleted chat; a resend of
    // mail accepted before the deletion still answers its receipt.
    let child = fixture.spawn(root);
    fixture
        .operation(AgentActor::User, &change(&child, AgentState::Cancelled))
        .unwrap();
    assert_eq!(
        refusal(deliver(
            &mut fixture,
            &request(child.id, uuid::Uuid::now_v7(), "Hi."),
            8
        )),
        ExternalMailRefusal::Cancelled
    );
    let message = uuid::Uuid::now_v7();
    let before = receipt(deliver(&mut fixture, &request(root, message, "Before."), 9));
    let session = fixture.store.get_session(root).unwrap();
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::ArchiveSession {
                session_id: root,
                expected_revision: session.metadata_revision,
            }),
            10,
        )
        .unwrap();
    assert_eq!(
        refusal(deliver(
            &mut fixture,
            &request(root, uuid::Uuid::now_v7(), "After."),
            11
        )),
        ExternalMailRefusal::Archived
    );
    let resent = receipt(deliver(
        &mut fixture,
        &request(root, message, "Before."),
        12,
    ));
    assert!(resent.duplicate);
    assert_eq!(resent.mail_id, before.mail_id);
}

#[test]
fn stopped_or_busy_chats_hold_or_queue_the_mail() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    fixture.policy.engine_available = false;
    let held = receipt(deliver(
        &mut fixture,
        &request(root, uuid::Uuid::now_v7(), "Hold."),
        5,
    ));
    assert_eq!(held.disposition, ExternalDisposition::Held);
    assert_eq!(held.reason, Some(HoldReason::EngineStopped));
    assert!(held.text.contains("engine is stopped"), "{}", held.text);
    fixture.policy.engine_available = true;

    // A running turn reads it before its next model request.
    let lease = fixture.run(root, fixture.branch);
    let queued = receipt(deliver(
        &mut fixture,
        &request(root, uuid::Uuid::now_v7(), "Busy."),
        6,
    ));
    assert_eq!(queued.disposition, ExternalDisposition::Queued);
    assert_eq!(queued.reason, None);
    assert_eq!(queued.run_id, Some(lease.run_id));

    // A turn paused by the user holds it.
    fixture
        .store
        .execute(&CommandRequest::new(Command::RequestRunPause { lease }), 7)
        .unwrap();
    let mut wake = request(root, uuid::Uuid::now_v7(), "Paused.");
    wake.scheduled_wake = true;
    let paused = receipt(deliver(&mut fixture, &wake, 8));
    assert!(
        !fixture
            .store
            .has_scheduled_wake(root, lease.run_id)
            .unwrap()
    );
    assert_eq!(paused.disposition, ExternalDisposition::Held);
    assert_eq!(paused.reason, Some(HoldReason::UserPaused));
    assert_eq!(paused.run_id, Some(lease.run_id));
}

#[test]
fn summaries_name_the_external_sender() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let mut quiet = request(root, uuid::Uuid::now_v7(), "No reply wanted.");
    quiet.expects_reply = false;
    let accepted = receipt(deliver(&mut fixture, &quiet, 10));
    assert!(!fixture.store.reply_needed_mail(root).unwrap());
    let summary = fixture.store.mailbox_summary(root, ENGINE, 20).unwrap();
    assert_eq!(summary.unread_count, 1);
    let line = &summary.unread[0];
    assert_eq!(line.id, accepted.mail_id);
    assert_eq!(line.origin, AgentMailOrigin::External);
    assert_eq!(line.from_name, LABEL);
    assert_eq!(line.preview, "No reply wanted.");
    assert_eq!(
        line.external.as_ref().map(|sender| sender.expects_reply),
        Some(false)
    );
}

#[test]
fn checkpoint_notes_restate_read_external_mail_that_expected_a_reply() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    assert_eq!(fixture.store.checkpoint_notes(root).unwrap(), None);
    let message = uuid::Uuid::now_v7();
    receipt(deliver(
        &mut fixture,
        &request(root, message, "Can you review PR 12?"),
        5,
    ));
    let mut notice = request(root, uuid::Uuid::now_v7(), "FYI only.");
    notice.expects_reply = false;
    receipt(deliver(&mut fixture, &notice, 6));
    // Unread mail is restated by the mail itself, not by the notes.
    assert_eq!(fixture.store.checkpoint_notes(root).unwrap(), None);
    let branch = fixture.branch;
    let lease = fixture.run(root, branch);
    consume(&mut fixture, root, branch, lease, 2);
    let notes = fixture.store.checkpoint_notes(root).unwrap().unwrap();
    // The notes name the message, never its body: they go into a
    // checkpoint, which is not wrapped as data.
    assert!(
        notes
            .lines()
            .any(|line| line == format!("- message_id {message} from external sender \"{LABEL}\"")),
        "{notes}"
    );
    assert!(!notes.contains("Can you review PR 12?"), "{notes}");
    assert!(
        notes.contains("Quip cannot see whether you replied"),
        "{notes}"
    );
    assert!(notes.contains("agent_mail_read"), "{notes}");
    assert!(!notes.contains("FYI only."), "{notes}");

    // A checkpoint restates it once: the next one does not.
    let revision = fixture.store.get_branch(branch).unwrap().context_revision;
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::AppendNode {
                session_id: root,
                branch_id: branch,
                expected_revision: revision,
                id: NodeId::new(),
                payload: NodePayload::Compaction {
                    summary: "The user waits for a review.".into(),
                    first_kept: None,
                    source_revision: revision,
                    system_checkpoint: SystemPatch::default(),
                    controller_notes: None,
                },
                lease: Some(lease),
                consume_mail: None,
            }),
            12,
        )
        .unwrap();
    assert_eq!(fixture.store.checkpoint_notes(root).unwrap(), None);
    // Mail read after that checkpoint is restated at the next.
    let later = uuid::Uuid::now_v7();
    receipt(deliver(
        &mut fixture,
        &request(root, later, "And PR 14?"),
        13,
    ));
    consume(&mut fixture, root, branch, lease, 3);
    let notes = fixture.store.checkpoint_notes(root).unwrap().unwrap();
    assert!(notes.contains(&later.to_string()), "{notes}");
    assert!(!notes.contains(&message.to_string()), "{notes}");
}

#[test]
fn checkpoint_pairs_external_reply_ids_with_local_read_calls() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let branch = fixture.branch;
    let mut letters = Vec::new();
    for n in 1..=5 {
        let letter = request(root, uuid::Uuid::now_v7(), &format!("Private request {n}"));
        let accepted = receipt(deliver(&mut fixture, &letter, 4 + n));
        letters.push((letter, accepted.mail_id));
    }
    let lease = fixture.run(root, branch);
    consume(&mut fixture, root, branch, lease, 5);
    let notes = fixture.store.checkpoint_notes(root).unwrap().unwrap();
    assert!(!notes.contains("Private request"));
    assert!(!notes.contains(&letters[0].0.message_id.to_string()));
    let calls: Vec<_> = notes
        .lines()
        .filter_map(|line| line.strip_prefix("  agent_mail_read "))
        .collect();
    assert_eq!(calls.len(), 4, "{notes}");
    for (call, (letter, local)) in calls.iter().zip(letters.iter().rev()) {
        let message = letter.message_id;
        assert!(notes.contains(&format!(
            "- message_id {message} from external sender \"{LABEL}\"\n  agent_mail_read {call}"
        )));
        let args: serde_json::Value = serde_json::from_str(call).unwrap();
        assert_eq!(args, serde_json::json!({"mail": [local]}));
        let ids: Vec<MailId> = serde_json::from_value(args["mail"].clone()).unwrap();
        let read = fixture.store.read_agent_mail(root, &ids).unwrap();
        assert_eq!(read[0].item.mail.body, letter.body);
        let wrong_id = fixture.store.read_agent_mail(root, &[MailId(message)]);
        assert!(wrong_id.is_err());
    }
}

/// Stages `session`'s unread mail through `through` in one mail node as
/// `staging` stages it, and appends the model's answer after it.
fn stage(
    fixture: &mut Fixture,
    (session, branch): (SessionId, BranchId),
    lease: RunLease,
    through: MailSequence,
    staging: MailStaging,
) {
    stage_with(fixture, (session, branch), lease, through, staging, true);
}

/// Stages `session`'s unread mail through `through` in one mail node as
/// `staging` stages it; with `answered`, appends the model's answer after it,
/// and without it leaves the model request open, as a turn stopped then
/// leaves it.
fn stage_with(
    fixture: &mut Fixture,
    (session, branch): (SessionId, BranchId),
    lease: RunLease,
    through: MailSequence,
    staging: MailStaging,
    answered: bool,
) {
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::MarkMailDelivered {
                session_id: session,
                through,
            }),
            20,
        )
        .unwrap();
    let (cursor, items) = fixture.store.pending_agent_context(session, 64).unwrap();
    let items: Vec<AgentInboxItem> = items
        .into_iter()
        .filter(|item| item.item.sequence <= through)
        .collect();
    let envelope = fixture
        .store
        .mail_envelope(session, &items, 20)
        .unwrap()
        .map(|envelope| {
            Box::new(MailEnvelope {
                staging: Some(staging),
                ..envelope
            })
        });
    for (payload, consume_mail) in [
        (
            NodePayload::AgentMail {
                items,
                framing: (staging == MailStaging::AnswerRun).then(|| "Answer run.".to_owned()),
                envelope,
            },
            Some(MailConsumption {
                expected_consumed: cursor.consumed,
                through,
            }),
        ),
        (
            NodePayload::Message(Message::text(Role::Assistant, "Read.")),
            None,
        ),
    ]
    .into_iter()
    .take(if answered { 2 } else { 1 })
    {
        append(
            fixture,
            (session, branch),
            lease,
            NodeId::new(),
            payload,
            consume_mail,
        );
    }
}

fn append(
    fixture: &mut Fixture,
    (session, branch): (SessionId, BranchId),
    lease: RunLease,
    id: NodeId,
    payload: NodePayload,
    consume_mail: Option<MailConsumption>,
) {
    let revision = fixture.store.get_branch(branch).unwrap().context_revision;
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::AppendNode {
                session_id: session,
                branch_id: branch,
                expected_revision: revision,
                id,
                payload,
                lease: Some(lease),
                consume_mail,
            }),
            21,
        )
        .unwrap();
}

/// The unread mail of `session`, as its inbox lists it.
fn unread(fixture: &Fixture, session: SessionId) -> Vec<AgentInboxItem> {
    fixture
        .store
        .agent_inbox_page(
            session,
            quip_store::InboxQuery {
                limit: 16,
                unread_only: true,
                ..Default::default()
            },
            ENGINE,
            30,
        )
        .unwrap()
}

#[test]
fn a_byte_limited_inbox_page_never_skips_mail_before_an_owed_external_reply() {
    let mut fixture = Fixture::new();
    let (root, branch) = (fixture.root, fixture.branch);
    let child = fixture.spawn(root);
    let owed = request(root, uuid::Uuid::now_v7(), "Can you review this?");
    receipt(deliver(&mut fixture, &owed, 5));
    let lease = fixture.run(root, branch);
    stage(
        &mut fixture,
        (root, branch),
        lease,
        1,
        MailStaging::AnswerRun,
    );
    assert_eq!(fixture.store.owed_external_replies(root).unwrap().len(), 1);

    // These unread messages fill the byte budget before the item limit.
    // The older external message still belongs on the last page.
    let actor = AgentActor::Session {
        id: child.id,
        lease: fixture.run_agent(&child),
    };
    let body = "x".repeat(64 * 1024);
    for _ in 0..33 {
        fixture
            .operation(actor, &send(child.id, root, MailKind::Update, None, &body))
            .unwrap();
    }
    let mut before = None;
    let mut seen = Vec::new();
    for _ in 0..2 {
        let page = fixture
            .store
            .agent_inbox_page(
                root,
                quip_store::InboxQuery {
                    after: 0,
                    before,
                    limit: 100,
                    unread_only: true,
                    newest_first: true,
                },
                ENGINE,
                30,
            )
            .unwrap();
        assert!(!page.is_empty());
        before = page.last().map(|item| item.item.sequence);
        seen.extend(page.iter().map(|item| item.item.sequence));
    }
    assert_eq!(seen, (1..=34).rev().collect::<Vec<_>>());
}

/// External mail that expects a reply and that a one-turn answer run read
/// stays unread, its reply owed, until a full turn is asked for it: the
/// node that asks, whose ID derives from the chat and the mail, ends the
/// obligation. Mail that expects no reply, and mail a full turn read, are
/// read as other mail is.
#[test]
fn a_reply_an_answer_run_could_not_send_is_owed_until_a_full_turn_is_asked() {
    let mut fixture = Fixture::new();
    let (root, branch) = (fixture.root, fixture.branch);
    let owed = request(root, uuid::Uuid::now_v7(), "Can you review PR 12?");
    let mut notice = request(root, uuid::Uuid::now_v7(), "FYI only.");
    notice.expects_reply = false;
    let owed_receipt = receipt(deliver(&mut fixture, &owed, 5));
    let notice_receipt = receipt(deliver(&mut fixture, &notice, 6));
    let lease = fixture.run(root, branch);
    stage(
        &mut fixture,
        (root, branch),
        lease,
        2,
        MailStaging::AnswerRun,
    );
    let cursor = fixture.store.mailbox_cursor(root).unwrap();
    assert_eq!((cursor.consumed, cursor.read), (2, 2));

    let sender = ExternalMail {
        label: LABEL.into(),
        message_id: owed.message_id,
        expects_reply: true,
    };
    assert_eq!(
        fixture.store.owed_external_replies(root).unwrap(),
        vec![(owed_receipt.mail_id, sender)]
    );
    let state = |fixture: &Fixture, mail| {
        fixture
            .store
            .external_mail_state(root, mail, ENGINE, 30)
            .unwrap()
            .unwrap()
    };
    // The run that read it is still live, so the next request takes it up.
    assert_eq!(state(&fixture, owed_receipt.mail_id), MailState::Pending);
    assert_eq!(state(&fixture, notice_receipt.mail_id), MailState::Read);
    let listed = unread(&fixture, root);
    assert_eq!(
        listed
            .iter()
            .map(|item| item.item.mail.id)
            .collect::<Vec<_>>(),
        vec![owed_receipt.mail_id]
    );
    assert_eq!(listed[0].state, Some(MailState::Pending));
    let summary = fixture.store.mailbox_summary(root, ENGINE, 30).unwrap();
    assert_eq!(summary.unread_count, 1);
    assert_eq!(summary.unread.len(), 1);
    assert_eq!(summary.unread[0].id, owed_receipt.mail_id);

    // The node that asks the full turn for it ends the obligation.
    append(
        &mut fixture,
        (root, branch),
        lease,
        quip_store::external_reply_node_id(root, owed_receipt.mail_id),
        NodePayload::CustomMessage {
            kind: "quip_external_reply".into(),
            content: vec![ContentBlock::text("Reply now.")],
            display: false,
        },
        None,
    );
    assert!(
        fixture
            .store
            .owed_external_replies(root)
            .unwrap()
            .is_empty()
    );
    assert_eq!(state(&fixture, owed_receipt.mail_id), MailState::Read);
    assert!(unread(&fixture, root).is_empty());
    assert_eq!(
        fixture
            .store
            .mailbox_summary(root, ENGINE, 30)
            .unwrap()
            .unread_count,
        0
    );
    // The ID is the chat's and the mail's own.
    assert_ne!(
        quip_store::external_reply_node_id(root, owed_receipt.mail_id),
        quip_store::external_reply_node_id(SessionId::new(), owed_receipt.mail_id)
    );
    assert_ne!(
        quip_store::external_reply_node_id(root, owed_receipt.mail_id),
        quip_store::external_reply_node_id(root, notice_receipt.mail_id)
    );

    // A full turn that reads such mail owes nothing afterwards.
    let later = request(root, uuid::Uuid::now_v7(), "And PR 14?");
    let later_receipt = receipt(deliver(&mut fixture, &later, 22));
    stage(&mut fixture, (root, branch), lease, 3, MailStaging::Turn);
    assert!(
        fixture
            .store
            .owed_external_replies(root)
            .unwrap()
            .is_empty()
    );
    assert_eq!(state(&fixture, later_receipt.mail_id), MailState::Read);
}

/// External mail that a full turn staged and was stopped before its model
/// answered is first read by the one-turn answer run that other mail starts
/// next: the reply is owed as if that run had staged it, whether the run
/// staged new mail of its own or appended its framing after the stopped
/// turn's mail. Mail a full turn's model answered owes nothing, whatever
/// answer run comes later.
#[test]
fn a_reply_is_owed_when_an_answer_run_answers_mail_a_stopped_turn_staged() {
    let kept = |fixture: &Fixture, mail| {
        fixture
            .store
            .owed_external_replies(fixture.root)
            .unwrap()
            .into_iter()
            .map(|(owed, _)| owed)
            .collect::<Vec<_>>()
            == vec![mail]
    };
    let state = |fixture: &Fixture, mail| {
        fixture
            .store
            .external_mail_state(fixture.root, mail, ENGINE, 30)
            .unwrap()
            .unwrap()
    };
    for framed in [false, true] {
        let mut fixture = Fixture::new();
        let (root, branch) = (fixture.root, fixture.branch);
        let owed = receipt(deliver(
            &mut fixture,
            &request(root, uuid::Uuid::now_v7(), "Can you review PR 12?"),
            5,
        ));
        let lease = fixture.run(root, branch);
        // The full turn stages it and is stopped with its request open.
        stage_with(
            &mut fixture,
            (root, branch),
            lease,
            1,
            MailStaging::Turn,
            false,
        );
        let cursor = fixture.store.mailbox_cursor(root).unwrap();
        assert_eq!((cursor.consumed, cursor.read), (1, 0));
        assert!(
            fixture
                .store
                .owed_external_replies(root)
                .unwrap()
                .is_empty()
        );
        assert_eq!(state(&fixture, owed.mail_id), MailState::Staged);

        // An answer run's model is the first to answer it.
        if framed {
            // The run found nothing new to stage and framed the stopped
            // turn's mail.
            append(
                &mut fixture,
                (root, branch),
                lease,
                NodeId::new(),
                NodePayload::CustomMessage {
                    kind: "answer_framing".into(),
                    content: vec![ContentBlock::text("Answer run.")],
                    display: false,
                },
                None,
            );
            // While its request is open, the reply is owed already.
            assert!(kept(&fixture, owed.mail_id), "framed");
            append(
                &mut fixture,
                (root, branch),
                lease,
                NodeId::new(),
                NodePayload::Message(Message::text(Role::Assistant, "Answered.")),
                None,
            );
        } else {
            // The question that started the run, which reads both.
            let mut question = request(root, uuid::Uuid::now_v7(), "Status?");
            question.expects_reply = false;
            receipt(deliver(&mut fixture, &question, 6));
            stage(
                &mut fixture,
                (root, branch),
                lease,
                2,
                MailStaging::AnswerRun,
            );
        }
        let cursor = fixture.store.mailbox_cursor(root).unwrap();
        assert_eq!(cursor.read, cursor.consumed, "framed: {framed}");
        assert!(kept(&fixture, owed.mail_id), "framed: {framed}");
        assert_ne!(state(&fixture, owed.mail_id), MailState::Read);
        assert_eq!(
            unread(&fixture, root)
                .iter()
                .map(|item| item.item.mail.id)
                .collect::<Vec<_>>(),
            vec![owed.mail_id]
        );
        let summary = fixture.store.mailbox_summary(root, ENGINE, 30).unwrap();
        assert_eq!(summary.unread_count, 1, "framed: {framed}");
        assert_eq!(
            summary
                .unread
                .iter()
                .map(|line| line.id)
                .collect::<Vec<_>>(),
            vec![owed.mail_id]
        );

        // The full turn's note ends it.
        append(
            &mut fixture,
            (root, branch),
            lease,
            quip_store::external_reply_node_id(root, owed.mail_id),
            NodePayload::CustomMessage {
                kind: "quip_external_reply".into(),
                content: vec![ContentBlock::text("Reply now.")],
                display: false,
            },
            None,
        );
        assert!(
            fixture
                .store
                .owed_external_replies(root)
                .unwrap()
                .is_empty()
        );
        assert_eq!(state(&fixture, owed.mail_id), MailState::Read);
    }

    // Mail a full turn's model answered owes nothing, though an answer run
    // reads other mail right after.
    let mut fixture = Fixture::new();
    let (root, branch) = (fixture.root, fixture.branch);
    let read = receipt(deliver(
        &mut fixture,
        &request(root, uuid::Uuid::now_v7(), "Can you review PR 12?"),
        5,
    ));
    let lease = fixture.run(root, branch);
    stage(&mut fixture, (root, branch), lease, 1, MailStaging::Turn);
    let mut question = request(root, uuid::Uuid::now_v7(), "Status?");
    question.expects_reply = false;
    receipt(deliver(&mut fixture, &question, 6));
    stage(
        &mut fixture,
        (root, branch),
        lease,
        2,
        MailStaging::AnswerRun,
    );
    assert!(
        fixture
            .store
            .owed_external_replies(root)
            .unwrap()
            .is_empty()
    );
    assert_eq!(state(&fixture, read.mail_id), MailState::Read);
}

/// While the answer run that owes a reply has its model request open, the
/// owed mail is past the read cursor: the mailbox summary lists it once and
/// counts it once, as it does once that model answered.
#[test]
fn the_summary_counts_owed_mail_once_while_the_answer_run_reads_it() {
    let mut fixture = Fixture::new();
    let (root, branch) = (fixture.root, fixture.branch);
    let owed = receipt(deliver(
        &mut fixture,
        &request(root, uuid::Uuid::now_v7(), "Can you review PR 12?"),
        5,
    ));
    let lease = fixture.run(root, branch);
    stage_with(
        &mut fixture,
        (root, branch),
        lease,
        1,
        MailStaging::AnswerRun,
        false,
    );
    let later = receipt(deliver(
        &mut fixture,
        &request(root, uuid::Uuid::now_v7(), "And PR 14?"),
        6,
    ));
    let cursor = fixture.store.mailbox_cursor(root).unwrap();
    assert_eq!((cursor.read, cursor.consumed), (0, 1));
    assert_eq!(
        fixture
            .store
            .owed_external_replies(root)
            .unwrap()
            .into_iter()
            .map(|(mail, _)| mail)
            .collect::<Vec<_>>(),
        vec![owed.mail_id]
    );
    let both = vec![owed.mail_id, later.mail_id];
    let listed = |fixture: &Fixture| {
        let summary = fixture.store.mailbox_summary(root, ENGINE, 30).unwrap();
        (
            summary.unread_count,
            summary
                .unread
                .iter()
                .map(|line| line.id)
                .collect::<Vec<_>>(),
        )
    };
    let (count, lines) = listed(&fixture);
    assert_eq!(count, 2);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(both.iter().all(|mail| lines.contains(mail)), "{lines:?}");
    assert_eq!(
        unread(&fixture, root)
            .iter()
            .map(|item| item.item.mail.id)
            .collect::<Vec<_>>(),
        both
    );

    // Its model answers: the owed mail is behind the cursor and still
    // counted once.
    append(
        &mut fixture,
        (root, branch),
        lease,
        NodeId::new(),
        NodePayload::Message(Message::text(Role::Assistant, "Answered.")),
        None,
    );
    let cursor = fixture.store.mailbox_cursor(root).unwrap();
    assert_eq!((cursor.read, cursor.consumed), (1, 1));
    let (count, lines) = listed(&fixture);
    assert_eq!(count, 2);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(both.iter().all(|mail| lines.contains(mail)), "{lines:?}");
}

/// Mail from outside Quip never starts a one-turn answer run, which could
/// not reply through the service that delivered it: where other waking mail
/// would start one, it is held until the chat's next full turn, and the
/// receipt says why.
#[test]
fn external_mail_waits_for_a_full_turn_where_an_answer_run_would_read_it() {
    // A root the user paused, with one-turn answers on.
    let mut fixture = Fixture::new();
    let root = fixture.root;
    fixture.policy.paused_root = PausedRootMail::OneTurn;
    let lease = fixture.run(root, fixture.branch);
    fixture
        .store
        .execute(&CommandRequest::new(Command::RequestRunPause { lease }), 7)
        .unwrap();
    run_state(&mut fixture, lease, RunState::Paused);
    let paused = receipt(deliver(
        &mut fixture,
        &request(root, uuid::Uuid::now_v7(), "Paused?"),
        8,
    ));
    assert_eq!(paused.disposition, ExternalDisposition::Held);
    assert_eq!(paused.reason, Some(HoldReason::UserPaused));
    assert_eq!(
        paused.state,
        Some(MailState::Held {
            reason: HoldReason::UserPaused
        })
    );
    let claim = fixture
        .store
        .try_claim_agent_turn_with(root, "fixture-qwen", PausedRootMail::OneTurn, 9)
        .unwrap();
    assert!(matches!(claim, AgentClaim::Idle), "{claim:?}");
    // The inbox shows it held, as one-turn answers would otherwise read it.
    assert_eq!(
        fixture
            .store
            .external_mail_state(root, paused.mail_id, ENGINE_ONE_TURN, 9)
            .unwrap(),
        Some(MailState::Held {
            reason: HoldReason::UserPaused
        })
    );

    // A child that finished its work.
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let lease = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 3)
        .unwrap()
        .expect("the child's first turn")
        .run
        .lease();
    let child = fixture.store.get_agent(child.id).unwrap();
    run_state(&mut fixture, lease, RunState::Completed);
    fixture
        .operation(
            AgentActor::Controller,
            &change(&child, AgentState::Complete),
        )
        .unwrap();
    fixture.store.settle_agent_turn(lease.run_id, 4).unwrap();
    let finished = receipt(deliver(
        &mut fixture,
        &request(child.id, uuid::Uuid::now_v7(), "Still there?"),
        5,
    ));
    assert_eq!(finished.disposition, ExternalDisposition::Held);
    assert_eq!(
        finished.reason,
        Some(HoldReason::Blocked {
            reason: "the agent finished its work".into()
        })
    );
    assert!(
        finished.text.contains("the agent finished its work"),
        "{}",
        finished.text
    );
    let claim = fixture
        .store
        .try_claim_agent_turn(child.id, "fixture-qwen", 6)
        .unwrap();
    assert!(matches!(claim, AgentClaim::Idle), "{claim:?}");

    // A root whose goal is blocked.
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let state = fixture
        .blobs
        .put(b"{}".as_slice(), GOAL_STATE_MEDIA_TYPE, 2)
        .unwrap();
    fixture
        .store
        .execute_goal_operation(&fixture.blobs, CommandId::new(), &"create", 2, |tx| {
            tx.create_goal(
                GoalId::new(),
                root,
                GoalSlot::Active,
                GoalCheckpoint {
                    controller_revision: 1,
                    status: GoalStatusKind::Blocked,
                    wake_at: None,
                    attempt: None,
                    state,
                },
            )?;
            Ok(())
        })
        .unwrap();
    let blocked = receipt(deliver(
        &mut fixture,
        &request(root, uuid::Uuid::now_v7(), "Unblocked yet?"),
        5,
    ));
    assert_eq!(blocked.disposition, ExternalDisposition::Held);
    assert_eq!(
        blocked.reason,
        Some(HoldReason::Blocked {
            reason: "its goal is blocked".into()
        })
    );
    let claim = fixture
        .store
        .try_claim_answer_run(root, "fixture-qwen", PausedRootMail::Hold, 6)
        .unwrap();
    assert!(matches!(claim, AgentClaim::Idle), "{claim:?}");
}

/// An imported chat never starts a turn for mail, so the receipt says the
/// mail is queued for the next turn the user starts, not that it started one.
#[test]
fn an_imported_chat_queues_the_mail_for_the_users_next_turn() {
    let source = Fixture::new();
    let mut bytes = Vec::new();
    source
        .store
        .export_session_jsonl(source.root, &source.blobs, &mut bytes, 3)
        .unwrap();
    let inspected = quip_store::inspect_session_export(&bytes[..]).unwrap();
    let mut fixture = Fixture::new();
    let (imported, applied) = fixture
        .store
        .import_session_export(
            &bytes[..],
            &fixture.blobs,
            quip_store::SessionImportRequest {
                export: &inspected,
                cwd: "/tmp",
                environment: EnvironmentId::new(),
            },
            4,
        )
        .unwrap();
    assert!(applied);
    let message = uuid::Uuid::now_v7();
    let queued = receipt(deliver(
        &mut fixture,
        &request(imported.id, message, "Hello."),
        5,
    ));
    assert_eq!(queued.disposition, ExternalDisposition::Queued);
    assert_eq!(queued.run_id, None);
    assert_eq!(queued.state, Some(MailState::Queued));
    assert!(queued.text.contains("imported"), "{}", queued.text);
    // A claim cannot start a run on imported history without a user turn;
    // the scheduler takes the conflict as nothing to start.
    let claim = fixture
        .store
        .try_claim_agent_turn(imported.id, "fixture-qwen", 6);
    assert!(
        matches!(claim, Err(quip_store::StoreError::Conflict(_))),
        "{claim:?}"
    );
    let again = receipt(deliver(
        &mut fixture,
        &request(imported.id, message, "Hello."),
        7,
    ));
    assert_eq!(again.state, Some(MailState::Queued));
}

/// The mail node a turn appends keeps the sender wherever the history
/// goes: a forked chat, a JSONL export and its import, and the HTML page.
#[test]
fn read_external_mail_keeps_its_sender_in_forks_exports_and_imports() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let branch = fixture.branch;
    let message = uuid::Uuid::now_v7();
    receipt(deliver(
        &mut fixture,
        &request(root, message, "Can you review <PR 12>?"),
        5,
    ));
    let lease = fixture.run(root, branch);
    let (cursor, items) = fixture.store.pending_agent_context(root, 8).unwrap();
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::MarkMailDelivered {
                session_id: root,
                through: cursor.accepted,
            }),
            11,
        )
        .unwrap();
    let revision = fixture.store.get_branch(branch).unwrap().context_revision;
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
                lease: Some(lease),
                consume_mail: Some(MailConsumption {
                    expected_consumed: cursor.consumed,
                    through: cursor.accepted,
                }),
            }),
            11,
        )
        .unwrap();
    let sender = ExternalMail {
        label: LABEL.into(),
        message_id: message,
        expects_reply: true,
    };
    let external = |store: &Store, chat: SessionId| -> Vec<(AgentMailOrigin, ExternalMail)> {
        let session = store.get_session(chat).unwrap();
        store
            .read_branch(session.active_branch, None, 100)
            .unwrap()
            .into_iter()
            .filter_map(|node| match node.payload {
                NodePayload::AgentMail { items, .. } => Some(items),
                _ => None,
            })
            .flatten()
            .filter_map(|item| item.context)
            .map(|context| (context.origin, context.external.unwrap()))
            .collect()
    };
    let expected = vec![(AgentMailOrigin::External, sender)];
    assert_eq!(external(&fixture.store, root), expected);
    run_state(&mut fixture, lease, RunState::Completed);

    let session = fixture.store.get_session(root).unwrap();
    let context_revision = fixture
        .store
        .get_branch(session.active_branch)
        .unwrap()
        .context_revision;
    let fork = SessionId::new();
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::ForkSession {
                source_session_id: root,
                expected_revision: session.metadata_revision,
                expected_context_revision: context_revision,
                target: SessionForkTarget::ActiveLeaf,
                id: fork,
                branch_id: BranchId::new(),
                cwd: None,
                environment: None,
            }),
            12,
        )
        .unwrap();
    assert_eq!(external(&fixture.store, fork), expected);

    let mut bytes = Vec::new();
    fixture
        .store
        .export_session_jsonl(root, &fixture.blobs, &mut bytes, 13)
        .unwrap();
    let inspected = quip_store::inspect_session_export(&bytes[..]).unwrap();
    let mut target = Fixture::new();
    let (imported, applied) = target
        .store
        .import_session_export(
            &bytes[..],
            &target.blobs,
            quip_store::SessionImportRequest {
                export: &inspected,
                cwd: "/tmp",
                environment: EnvironmentId::new(),
            },
            14,
        )
        .unwrap();
    assert!(applied);
    assert_eq!(external(&target.store, imported.id), expected);

    let mut page = Vec::new();
    fixture
        .store
        .export_session_html(root, &fixture.blobs, &mut page, 15)
        .unwrap();
    let page = String::from_utf8(page).unwrap();
    assert!(
        page.contains(&format!(
            "<div class=\"custom-label\">External mail from {LABEL} \u{b7} message {message} \u{b7} expects a reply</div>"
        )),
        "{page}"
    );
    assert!(page.contains("Can you review &lt;PR 12&gt;?"));
}
