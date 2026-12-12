//! External mail (gent-host): one message from outside Quip accepted into
//! one chat as waking mail, with a durable receipt that a resend repeats.

use super::*;
use quip_store::{AgentClaim, MailView, external_mail_id};

const ENGINE: MailView = MailView {
    engine_available: true,
    paused_root: PausedRootMail::Hold,
};
const LABEL: &str = "gent:alice@anza";

fn request(session_id: SessionId, message_id: uuid::Uuid, body: &str) -> ExternalMailRequest {
    ExternalMailRequest {
        session_id,
        sender: LABEL.into(),
        message_id,
        expects_reply: true,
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
    assert!(
        accepted.text.starts_with("Delivered to Parent chat"),
        "{}",
        accepted.text
    );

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
    assert!(fixture.store.reply_needed_mail(root).unwrap());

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
    let paused = receipt(deliver(
        &mut fixture,
        &request(root, uuid::Uuid::now_v7(), "Paused."),
        8,
    ));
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
    assert!(
        notes.contains(&format!(
            "- message_id {message} from external sender \"{LABEL}\": \"Can you review PR 12?\""
        )),
        "{notes}"
    );
    assert!(
        notes.contains("Quip cannot see whether you replied"),
        "{notes}"
    );
    assert!(!notes.contains("FYI only."), "{notes}");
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
