use super::super::super::{Buffer, Edit, Part, Syntax};
use super::*;
use crate::terminal::input::{Feedback, Input, pair};
use quip_types::{BranchId, RunId, RunLease, ToolInvocationId};
use rustix::io::write;
use std::cell::Cell;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

mod journey;

fn timed(review: Request) -> Box<TimedReview> {
    Box::new(TimedReview {
        review,
        remaining_ms: MAX_REVIEW_MS,
    })
}

#[test]
fn zero_and_out_of_range_budgets_are_rejected() {
    for remaining_ms in [0, MAX_REVIEW_MS + 1, u64::MAX] {
        assert!(
            Observed::new(
                now(),
                TimedReview {
                    review: request(),
                    remaining_ms
                }
            )
            .is_err()
        );
    }
}

impl Connection {
    fn fixture_proposal(
        &mut self,
        slots: &mut Slots,
        key: &SlotKey,
        request: Request,
        cancelled: CancellationToken,
    ) -> Result<review::Review, Rejected> {
        let observed = Observed::new(now(), *timed(request))?;
        self.propose(slots, key, observed, cancelled)
    }
}

fn selection(request: &Request) -> Selection {
    Selection {
        owner: request.from,
        recipient: request.recipient,
    }
}

fn request() -> Request {
    let root = SessionId::new();
    let actor = Actor {
        session: root,
        root,
        parent: None,
        branch: BranchId::new(),
        assignment: 0,
        lease: RunLease {
            run_id: RunId::new(),
            epoch: 1,
        },
    };
    Request {
        purpose: Purpose::Entry,
        from: actor,
        recipient: actor,
        invocation: ToolInvocationId::new(),
        snapshot: CommandId::new(),
        repository: Repository::new("fixture", "checks").unwrap(),
    }
}

fn child(parent: Actor) -> Actor {
    Actor {
        session: SessionId::new(),
        root: parent.root,
        parent: Some(parent.session),
        branch: BranchId::new(),
        assignment: 123,
        lease: RunLease {
            run_id: RunId::new(),
            epoch: 2,
        },
    }
}

fn fixture() -> (Slots, SlotKey, Request, Connection) {
    let mut value = Buffer::new();
    assert!(value.push(b"synthetic-value"));
    let request = request();
    let (connection, mut slots) = Connection::attach(request.from.root, true, CommandId::new());
    let mut added = slots
        .insert(
            Edit {
                remove_before: 0,
                parts: vec![Part::Value(Syntax::Command, value)],
            },
            &[],
            Instant::now() + REVIEW_TIME,
            |_| Ok(()),
        )
        .unwrap();
    (slots, added.keys.pop().unwrap(), request, connection)
}

fn view(width: usize, height: usize) -> review::View {
    review::View {
        width,
        height,
        changed: CancellationToken::new(),
    }
}

fn press(writer: &impl std::os::fd::AsFd, key: u8) {
    let sequence = format!("\x1b[{key}u");
    assert_eq!(write(writer, sequence.as_bytes()).unwrap(), sequence.len());
}

async fn consent(review: review::Review) -> review::Consent {
    let (writer, source) = pair().unwrap();
    let mut reader = Input::new(&source).unwrap();
    let challenge = review.challenge_for_fixture().to_owned();
    let approval = review.confirm(&mut reader, view(140, 16), |lines| {
        let display = lines.join("\n");
        assert!(
            display.contains("fixture/checks")
                && display.contains("api.github.com")
                && display.contains("{{SECRET_ID=")
        );
        assert!(!display.contains("synthetic-value"));
        Ok(())
    });
    tokio::pin!(approval);
    for byte in challenge.bytes().chain([13]) {
        assert!(
            timeout(Duration::from_millis(12), &mut approval)
                .await
                .is_err()
        );
        press(&writer, byte);
    }
    timeout(Duration::from_secs(2), approval)
        .await
        .unwrap()
        .unwrap()
}

#[test]
fn rejects_ambiguous_repositories_and_arbitrary_destinations() {
    for name in [
        "",
        "../org",
        "..",
        ".",
        "a b",
        "a?b",
        "a%2Fb",
        "a\\b",
        "b\r\nHost: test",
        "a#b",
        "a@host",
        "🦀",
    ] {
        assert!(Repository::new("owner", name).is_err());
    }
    for owner in [
        "",
        "-owner",
        "owner-",
        "a--b",
        "org.test",
        "o/r",
        "name@host",
    ] {
        assert!(Repository::new(owner, "repo").is_err());
    }
}

#[test]
fn accept_only_the_same_caller_or_a_single_live_parent_edge() {
    let mut req = request();
    let root = req.from;
    let a = child(root);
    let b = child(root);
    let c = child(a);
    for (from, to, valid) in [
        (root, root, true),
        (root, a, true),
        (a, root, true),
        (a, a, true),
        (a, c, true),
        (c, a, true),
        (a, b, false),
        (root, c, false),
        (c, root, false),
        (root, request().from, false),
        (root, Actor { assignment: 0, ..a }, false),
        (
            a,
            Actor {
                branch: BranchId::new(),
                ..a
            },
            false,
        ),
        (
            root,
            Actor {
                lease: root.lease,
                ..a
            },
            false,
        ),
    ] {
        req.from = from;
        req.recipient = to;
        req.purpose = if from.session == to.session {
            Purpose::Entry
        } else {
            Purpose::Offer(Reference::new(CommandId::new(), std::num::NonZeroU64::MIN))
        };
        assert_eq!(req.valid(root.session), valid);
    }
}

#[tokio::test]
async fn one_terminal_decision_spends_the_underlying_value_at_most_once() {
    let (mut slots, key, req, mut conn) = fixture();
    let (mut contender, _) = Connection::attach(req.from.root, true, CommandId::new());
    let first = conn
        .fixture_proposal(&mut slots, &key, req.clone(), CancellationToken::new())
        .unwrap();
    assert!(
        contender
            .fixture_proposal(&mut slots, &key, req.clone(), CancellationToken::new())
            .is_err()
    );
    let first = consent(first).await;
    let use_once = conn.reserve(&mut slots, first).unwrap();
    assert!(!slots.matches(&key));
    assert!(
        conn.fixture_proposal(&mut slots, &key, req, CancellationToken::new())
            .is_err()
    );
    conn.revoke();
    refused_before_tls(use_once).await;
}

#[tokio::test]
async fn changed_local_authority_invalidates_consent() {
    for case in 0..6 {
        let (mut slots, key, req, mut conn) = fixture();
        let cancel = CancellationToken::new();
        let decision = confirm(&mut conn, &mut slots, &key, req.clone(), cancel.clone()).await;
        assert!(
            conn.fixture_proposal(&mut slots, &key, req, cancel.clone())
                .is_err()
        );
        match case {
            0 => cancel.cancel(),
            1 => conn.revoke(),
            2 => slots.clear(),
            3 => slots.expire(Instant::now() + REVIEW_TIME),
            4 => conn.attachment = CommandId::new(),
            _ => {
                assert!(slots.revoke(&key));
            }
        }
        assert!(conn.reserve(&mut slots, decision).is_err());
        assert!(conn.pending.is_none());
    }
}

#[tokio::test]
async fn an_abandoned_entry_cannot_be_published() {
    for case in 0..3 {
        let (mut slots, key, req, mut conn) = fixture();
        let cancel = CancellationToken::new();
        let review = conn
            .fixture_proposal(&mut slots, &key, req.clone(), cancel.clone())
            .unwrap();
        assert!(conn.publish(&mut slots, &key, selection(&req)).is_err());
        match case {
            0 => drop(review),
            1 => drop(consent(review).await),
            _ => cancel.cancel(),
        }
        assert!(conn.publish(&mut slots, &key, selection(&req)).is_err());
        assert!(!slots.matches(&key));
    }
}

#[tokio::test]
async fn stale_decision_preserves_a_replacement_review() {
    let (mut slots, key, mut req, mut conn) = fixture();
    req.purpose = Purpose::Selected(conn.publish(&mut slots, &key, selection(&req)).unwrap());
    let old = CancellationToken::new();
    let late = confirm(&mut conn, &mut slots, &key, req.clone(), old.clone()).await;
    old.cancel();
    req.snapshot = CommandId::new();
    let current = confirm(&mut conn, &mut slots, &key, req, CancellationToken::new()).await;
    assert!(conn.reserve(&mut slots, late).is_err());
    assert!(conn.reserve(&mut slots, current).is_ok());
}

#[tokio::test]
async fn queued_keys_paste_clipping_and_failed_draw_cannot_grant_consent() {
    for case in 0..6 {
        let (mut slots, key, req, mut conn) = fixture();
        let review = conn
            .fixture_proposal(&mut slots, &key, req, CancellationToken::new())
            .unwrap();
        let (tx, source) = pair().unwrap();
        let mut reader = Input::new(&source).unwrap();
        let input = format!("{}\r", review.challenge_for_fixture());
        if case == 0 {
            write(&tx, input.as_bytes()).unwrap();
            timeout(Duration::from_secs(1), async {
                while !reader.ready().unwrap() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
        let result = timeout(
            Duration::from_secs(2),
            review.confirm(
                &mut reader,
                view(
                    if case == 1 { 15 } else { 150 },
                    if case == 2 { 2 } else { 20 },
                ),
                |_| {
                    match case {
                        3 => return Err(Rejected),
                        4 => {
                            write(&tx, b"\x1b[200~\r\x1b[201~").unwrap();
                        }
                        5 => {
                            write(&tx, input.as_bytes()).unwrap();
                        }
                        _ => panic!("premature review"),
                    }
                    Ok(())
                },
            ),
        )
        .await
        .unwrap();
        assert!(result.is_err() && slots.matches(&key));
        assert!(reader.feedback() == Some(Feedback::Blocked));
    }
}

#[test]
fn remote_and_reconnected_owners_cannot_claim_old_handles() {
    let (mut slots, key, req, mut conn) = fixture();
    let (mut remote, _) = Connection::attach(req.from.root, false, CommandId::new());
    assert!(
        remote
            .fixture_proposal(&mut slots, &key, req.clone(), CancellationToken::new())
            .is_err()
    );
    let (mut wrong, _) = Connection::attach(SessionId::new(), true, CommandId::new());
    assert!(
        wrong
            .fixture_proposal(&mut slots, &key, req.clone(), CancellationToken::new())
            .is_err()
    );
    let mut other = Slots::new();
    assert!(
        conn.fixture_proposal(&mut other, &key, req, CancellationToken::new())
            .is_err()
    );
}

#[tokio::test]
async fn abandoned_reviews_do_not_block_the_next_request_and_clear_cancels_a_reservation() {
    let (mut slots, key, mut req, mut conn) = fixture();
    req.purpose = Purpose::Selected(conn.publish(&mut slots, &key, selection(&req)).unwrap());
    let review = conn
        .fixture_proposal(&mut slots, &key, req.clone(), CancellationToken::new())
        .unwrap();
    drop(review);
    let decision = consent(
        conn.fixture_proposal(&mut slots, &key, req.clone(), CancellationToken::new())
            .unwrap(),
    )
    .await;
    drop(decision);
    let second = consent(
        conn.fixture_proposal(&mut slots, &key, req, CancellationToken::new())
            .unwrap(),
    )
    .await;
    let use_once = conn.reserve(&mut slots, second).unwrap();
    slots.clear();
    refused_before_tls(use_once).await;
}

async fn reserved() -> (Use, Slots, SlotKey, Connection, CancellationToken) {
    let (mut slots, key, request, mut connection) = fixture();
    let cancel = CancellationToken::new();
    let review = connection
        .fixture_proposal(&mut slots, &key, request, cancel.clone())
        .unwrap();
    let decision = consent(review).await;
    let operation = connection.reserve(&mut slots, decision).unwrap();
    assert!(!slots.matches(&key));
    (operation, slots, key, connection, cancel)
}

#[tokio::test]
async fn individual_revocation_after_reservation_keeps_the_replacement_slot() {
    let (operation, mut slots, key, _connection, _cancel) = reserved().await;
    let mut value = Buffer::new();
    assert!(value.push(b"new-synthetic"));
    let added = slots
        .insert(
            Edit {
                remove_before: 0,
                parts: vec![Part::Value(Syntax::Command, value)],
            },
            &[],
            Instant::now() + REVIEW_TIME,
            |_| Ok(()),
        )
        .unwrap();
    let replacement = &added.keys[0];
    assert_eq!(replacement.index, key.index);
    assert!(!Slots::new().revoke(&key));
    assert!(operation.approval.active());
    assert!(slots.revoke(&key));
    assert!(!slots.revoke(&key));
    assert!(slots.matches(replacement));
    refused_before_tls(operation).await;
}

/// Each synthetic responder consumes exactly one public metadata message.
/// Keep a copy of the expected IDs so the test can check the final receipt.
struct Responder {
    attachment: CommandId,
    expected: Request,
    seen: Cell<Option<CommandId>>,
    remaining_ms: u64,
}

impl Responder {
    fn new(attachment: CommandId, expected: Request) -> Self {
        Self {
            attachment,
            expected,
            seen: Cell::new(None),
            remaining_ms: MAX_REVIEW_MS,
        }
    }

    fn for_operation(operation: &Use) -> Self {
        Self::new(
            operation.approval.attachment,
            operation.approval.request.clone(),
        )
    }

    fn receive(&self, message: Exchange) -> CommandId {
        let Exchange::Claim {
            attachment,
            snapshot,
            correlation,
        } = message
        else {
            panic!("expected a claim")
        };
        assert_eq!(attachment, self.attachment);
        assert_eq!(snapshot, self.expected.snapshot);
        assert_ne!(correlation, snapshot);
        assert_ne!(correlation, attachment);
        assert!(self.seen.replace(Some(correlation)).is_none());
        correlation
    }

    fn finish(&self, outcome: Outcome) -> Exchange {
        Exchange::Finish {
            attachment: self.attachment,
            snapshot: self.expected.snapshot,
            correlation: self.seen.get().unwrap(),
            outcome,
        }
    }
}

impl LiveClaim for &Responder {
    async fn claim(self, message: Exchange) -> Result<Reply, Rejected> {
        let correlation = self.receive(message);
        Ok(Reply::Claimed {
            review: Box::new(TimedReview {
                review: self.expected.clone(),
                remaining_ms: self.remaining_ms,
            }),
            correlation,
        })
    }
}

fn fixture_channel() -> (github::Destination, tokio::io::DuplexStream) {
    let (stream, server) = tokio::io::duplex(32 * 1024);
    (
        github::Destination::Fixture {
            stream,
            trust: true,
            wrong_name: false,
        },
        server,
    )
}

async fn refused_before_tls(operation: Use) {
    let live = Responder::for_operation(&operation);
    let (destination, mut peer) = fixture_channel();
    timeout(Duration::from_secs(2), async {
        let result = operation.send(destination, &live).await;
        assert_eq!(result.outcome, Outcome::Refused);
        assert!(result.finish.is_none() && live.seen.get().is_none());
        assert_eq!(peer.read(&mut [0; 1]).await.unwrap(), 0);
    })
    .await
    .unwrap();
}

fn acceptor() -> tokio_rustls::TlsAcceptor {
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    let cert = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/tls/fixture-leaf.der"
    ));
    let key = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/tls/fixture-leaf.key.der"
    ));
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(cert.as_slice())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.as_slice())),
        )
        .unwrap();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config.send_tls13_tickets = 0;
    tokio_rustls::TlsAcceptor::from(Arc::new(config))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Case {
    Valid,
    WrongName,
    Untrusted,
    Disconnected,
    Truncated,
    Revoked,
    Redirect,
    Denied,
    ShortBody,
    NoReply,
}

#[tokio::test]
async fn approved_use_requires_authenticated_tls_and_spends_only_once() {
    for case in [
        Case::Valid,
        Case::WrongName,
        Case::Untrusted,
        Case::Disconnected,
        Case::Truncated,
        Case::Revoked,
        Case::Redirect,
        Case::Denied,
        Case::ShortBody,
        Case::NoReply,
    ] {
        let (operation, mut slots, key, _connection, _cancel) = reserved().await;
        exercise(operation, &mut slots, &key, case).await;
    }
}

async fn exercise(
    operation: Use,
    slots: &mut Slots,
    key: &SlotKey,
    case: Case,
) -> Option<CommandId> {
    let live = Responder::for_operation(&operation);
    let (stream, server) = tokio::io::duplex(32 * 1024);
    let client = operation.send(
        github::Destination::Fixture {
            stream,
            trust: case != Case::Untrusted,
            wrong_name: case == Case::WrongName,
        },
        &live,
    );
    let service = async {
        if case == Case::Disconnected {
            drop(server);
            return;
        }
        let handshake = acceptor().accept(server).await;
        if matches!(case, Case::WrongName | Case::Untrusted) {
            assert!(handshake.is_err());
            return;
        }
        let mut peer = handshake.unwrap();
        assert_eq!(peer.get_ref().1.server_name(), Some("api.github.com"));
        assert_eq!(
            peer.get_ref().1.alpn_protocol(),
            Some(b"http/1.1".as_slice())
        );
        let mut request = [0; 1024];
        let mut used = 0;
        while !request[..used].ends_with(b"\r\n\r\n") {
            let n = peer.read(&mut request[used..]).await.unwrap();
            assert!(n > 0);
            used += n;
        }
        let header = std::str::from_utf8(&request[..used]).unwrap();
        assert!(header.starts_with(
            "GET /repos/fixture/checks/actions/runs?per_page=1 HTTP/1.1\r\nHost: api.github.com\r\n"
        ));
        assert!(header.ends_with("Authorization: Bearer synthetic-value\r\n\r\n"));
        assert_eq!(header.matches("synthetic-value").count(), 1);
        if case == Case::Revoked {
            assert!(slots.revoke(key));
            let _ = peer.read(&mut request[..1]).await;
            return;
        }
        let data = r#"{"workflow_runs":[{"status":"completed","conclusion":"success","title":"synthetic-value"}]}"#;
        let response = if case == Case::NoReply {
            String::new()
        } else if case == Case::ShortBody {
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 23\r\n\r\n{}"
                .to_owned()
        } else if case == Case::Denied {
            let denial = r#"{"message":"synthetic\u002dvalue","other":"synthetic-value"}"#;
            format!(
                "HTTP/1.1 403 Forbidden\r\nContent-Length: {}\r\n\r\n{denial}",
                denial.len()
            )
        } else if case == Case::Redirect {
            "HTTP/1.1 302 Found\r\nLocation: https://elsewhere.invalid/\r\nContent-Length: 0\r\n\r\n".to_owned()
        } else {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-Reflected: synthetic-value\r\nContent-Length: {}\r\n\r\n{data}",
                data.len()
            )
        };
        for part in response.as_bytes().chunks(7) {
            peer.write_all(part).await.unwrap();
        }
        peer.flush().await.unwrap();
        if case != Case::Truncated {
            peer.shutdown().await.unwrap();
        }
    };
    let (result, ()) = timeout(Duration::from_secs(3), async {
        tokio::join!(client, service)
    })
    .await
    .unwrap();
    let expected = match case {
        Case::Valid => Outcome::Passed,
        Case::Revoked | Case::Truncated | Case::ShortBody | Case::NoReply => Outcome::Uncertain,
        Case::Denied => Outcome::Refused,
        _ => Outcome::Unavailable,
    };
    assert_eq!(result.outcome, expected, "{case:?}");
    if matches!(case, Case::WrongName | Case::Untrusted | Case::Disconnected) {
        assert!(result.finish.is_none() && live.seen.get().is_none());
    } else {
        assert_eq!(result.finish, Some(live.finish(expected)));
    }
    assert!(!slots.matches(key));
    assert!(!slots.revoke(key));
    live.seen.get()
}

#[tokio::test]
async fn a_cancelled_handshake_cannot_begin_an_http_request() {
    let (operation, mut slots, key, _connection, _cancel) = reserved().await;
    cancelled_handshake(operation, || {
        assert!(slots.revoke(&key));
    })
    .await;
}

async fn cancelled_handshake(operation: Use, cancel: impl FnOnce()) {
    let live = Responder::for_operation(&operation);
    let (destination, mut server) = fixture_channel();
    let client = operation.send(destination, &live);
    let service = async {
        let mut buf = [0; 16];
        assert!(server.read(&mut buf).await.unwrap() > 0);
        cancel();
        while server.read(&mut buf).await.unwrap() > 0 {}
    };
    let (result, ()) = timeout(Duration::from_secs(3), async {
        tokio::join!(client, service)
    })
    .await
    .unwrap();
    assert_eq!(result.outcome, Outcome::Refused);
    assert!(result.finish.is_none() && live.seen.get().is_none());
}

async fn confirm(
    connection: &mut Connection,
    slots: &mut Slots,
    key: &SlotKey,
    request: Request,
    cancelled: CancellationToken,
) -> review::Consent {
    consent(
        connection
            .fixture_proposal(slots, key, request, cancelled)
            .unwrap(),
    )
    .await
}

async fn approve_offer(
    conn: &mut Connection,
    slots: &mut Slots,
    key: &SlotKey,
    offer: Request,
    grant: CancellationToken,
) -> CommandId {
    let live = Responder::new(conn.attachment, offer.clone());
    let decision = confirm(conn, slots, key, offer, grant).await;
    assert!(live.seen.get().is_none());
    let confirmed = decision.confirm_offer(&live).await.unwrap();
    let receipt = conn.offer(slots, confirmed).unwrap();
    assert_eq!(receipt, live.finish(Outcome::Offered));
    live.seen.get().unwrap()
}

fn redeem(share: &Request) -> Request {
    let Purpose::Offer(reference) = &share.purpose else {
        panic!("expected offer")
    };
    Request {
        purpose: Purpose::Redeem {
            reference: reference.clone(),
            offer: share.invocation,
        },
        snapshot: CommandId::new(),
        invocation: ToolInvocationId::new(),
        ..share.clone()
    }
}

#[tokio::test]
async fn redemption_preserves_the_earlier_of_the_original_slot_and_the_offer_claim() {
    for slot_first in [true, false] {
        let (mut slots, key, mut offer, mut owner) = fixture();
        offer.recipient = child(offer.from);
        offer.purpose = Purpose::Offer(owner.publish(&mut slots, &key, selection(&offer)).unwrap());
        let original = now() + Duration::from_secs(if slot_first { 30 } else { 90 });
        slots.entries[key.index].as_mut().unwrap().expires = original;
        let decision = confirm(
            &mut owner,
            &mut slots,
            &key,
            offer.clone(),
            CancellationToken::new(),
        )
        .await;
        let mut responder = Responder::new(owner.attachment, offer.clone());
        responder.remaining_ms = 60_000;
        tokio::time::pause();
        let expected = original.min(now() + Duration::from_secs(60));
        let confirmed = decision.confirm_offer(&responder).await.unwrap();
        owner.offer(&mut slots, confirmed).unwrap();
        assert_eq!(slots.next_expiry(), Some(expected));
        let _review = owner
            .fixture_proposal(&mut slots, &key, redeem(&offer), CancellationToken::new())
            .unwrap();
        assert_eq!(owner.pending.as_ref().unwrap().approval.end(), expected);
        tokio::time::resume();
    }
}

#[tokio::test]
async fn selecting_a_label_needs_its_exact_local_owner_and_key() {
    let (mut slots, key, mut request, mut conn) = fixture();
    let reference = conn.publish(&mut slots, &key, selection(&request)).unwrap();
    let mut wrong = request.clone();
    let fresh = CancellationToken::new;
    assert!(conn.publish(&mut slots, &key, selection(&request)).is_err());
    assert!(
        conn.fixture_proposal(&mut slots, &key, wrong.clone(), fresh())
            .is_err()
    );
    wrong.purpose = Purpose::Selected(Reference::new(CommandId::new(), std::num::NonZeroU64::MIN));
    assert!(
        conn.fixture_proposal(&mut slots, &key, wrong.clone(), fresh())
            .is_err()
    );
    wrong.purpose = Purpose::Selected(reference.clone());
    wrong.from = child(request.from);
    wrong.recipient = wrong.from;
    assert!(
        conn.fixture_proposal(&mut slots, &key, wrong, fresh())
            .is_err()
    );
    request.purpose = Purpose::Selected(reference);
    let decision = confirm(&mut conn, &mut slots, &key, request, fresh()).await;
    let used = conn.reserve(&mut slots, decision).unwrap();
    assert!(slots.revoke(&key));
    refused_before_tls(used).await;
}

#[tokio::test]
async fn an_offer_never_spends_and_only_the_designated_relative_can_request_use() {
    for toward_parent in [false, true] {
        let (mut slots, key, mut offer, mut conn) = fixture();
        let parent = offer.from;
        let child = child(parent);
        if toward_parent {
            offer.from = child;
        } else {
            offer.recipient = child;
        }
        let reference = conn.publish(&mut slots, &key, selection(&offer)).unwrap();
        offer.purpose = Purpose::Offer(reference.clone());
        let grant = CancellationToken::new();
        let claim = redeem(&offer);
        let fresh = CancellationToken::new;
        assert!(
            conn.fixture_proposal(&mut slots, &key, claim.clone(), fresh())
                .is_err()
        );
        let decision = confirm(&mut conn, &mut slots, &key, offer.clone(), grant.clone()).await;
        assert!(conn.reserve(&mut slots, decision).is_err());
        assert!(slots.matches(&key));
        approve_offer(&mut conn, &mut slots, &key, offer.clone(), grant.clone()).await;
        assert!(slots.matches(&key));
        assert!(
            conn.fixture_proposal(&mut slots, &key, offer.clone(), fresh())
                .is_err()
        );
        for case in 0..10 {
            let mut invalid = claim.clone();
            match case {
                0 => invalid.from.lease.epoch += 1,
                1 => invalid.recipient.lease.epoch += 1,
                2 => invalid.repository = Repository::new("other", "checks").unwrap(),
                3 => invalid.invocation = offer.invocation,
                4 => invalid.snapshot = offer.snapshot,
                5 => invalid.recipient.branch = BranchId::new(),
                6 => {
                    invalid.purpose = Purpose::Redeem {
                        reference: reference.clone(),
                        offer: ToolInvocationId::new(),
                    }
                }
                7 => {
                    invalid.from = invalid.recipient;
                    invalid.purpose = Purpose::Selected(reference.clone());
                }
                8 => {
                    std::mem::swap(&mut invalid.from, &mut invalid.recipient);
                    invalid.purpose = Purpose::Offer(reference.clone());
                }
                _ => {
                    invalid.purpose = Purpose::Redeem {
                        reference: Reference::new(CommandId::new(), std::num::NonZeroU64::MIN),
                        offer: offer.invocation,
                    }
                }
            }
            assert!(
                conn.fixture_proposal(&mut slots, &key, invalid, fresh())
                    .is_err()
            );
        }
        let decision = confirm(&mut conn, &mut slots, &key, claim.clone(), fresh()).await;
        let used = conn.reserve(&mut slots, decision).unwrap();
        assert!(!slots.matches(&key));
        assert!(
            conn.fixture_proposal(&mut slots, &key, claim, fresh())
                .is_err()
        );
        assert!(used.approval.active());
        grant.cancel();
        refused_before_tls(used).await;
    }
}

#[tokio::test]
async fn cancelling_an_offer_after_its_recipients_consent_blocks_reservation() {
    let (mut slots, key, mut offer, mut conn) = fixture();
    offer.recipient = child(offer.from);
    let reference = conn.publish(&mut slots, &key, selection(&offer)).unwrap();
    offer.purpose = Purpose::Offer(reference);
    let grant = CancellationToken::new();
    let claim = redeem(&offer);
    approve_offer(&mut conn, &mut slots, &key, offer, grant.clone()).await;
    let decision = confirm(&mut conn, &mut slots, &key, claim, CancellationToken::new()).await;
    grant.cancel();
    assert!(conn.reserve(&mut slots, decision).is_err());
    assert!(!slots.matches(&key));
}

async fn shared(
    toward_parent: bool,
) -> (
    Slots,
    SlotKey,
    Request,
    Connection,
    CancellationToken,
    CommandId,
) {
    let (mut slots, key, mut offer, mut conn) = fixture();
    if toward_parent {
        offer.from = child(offer.from);
    } else {
        offer.recipient = child(offer.from);
    }
    slots.entries[key.index].as_mut().unwrap().expires = Instant::now() + 2 * REVIEW_TIME;
    let reference = conn.publish(&mut slots, &key, selection(&offer)).unwrap();
    offer.purpose = Purpose::Offer(reference);
    let grant = CancellationToken::new();
    let claim = redeem(&offer);
    let correlation = approve_offer(&mut conn, &mut slots, &key, offer, grant.clone()).await;
    (slots, key, claim, conn, grant, correlation)
}

#[tokio::test]
async fn both_directions_require_separate_live_claims_and_refuse_replay() {
    for toward_parent in [true, false] {
        for cancel in [true, false] {
            let (mut slots, key, claim, mut conn, grant, offer_id) = shared(toward_parent).await;
            let (mut other, _) = Connection::attach(claim.from.root, true, CommandId::new());
            assert!(
                other
                    .fixture_proposal(&mut slots, &key, claim.clone(), CancellationToken::new())
                    .is_err()
            );
            let consent = confirm(
                &mut conn,
                &mut slots,
                &key,
                claim.clone(),
                CancellationToken::new(),
            )
            .await;
            let operation = conn.reserve(&mut slots, consent).unwrap();
            if cancel {
                cancelled_handshake(operation, || grant.cancel()).await;
            } else {
                let use_id = exercise(operation, &mut slots, &key, Case::Valid)
                    .await
                    .unwrap();
                assert_ne!(offer_id, use_id);
            }
            assert!(
                conn.fixture_proposal(&mut slots, &key, claim, CancellationToken::new())
                    .is_err()
            );
        }
    }
}

#[tokio::test]
async fn an_expired_or_cancelled_offer_cannot_be_repurposed_for_direct_use() {
    for cancel in [true, false] {
        let (mut slots, key, claim, mut conn, grant, _) = shared(false).await;
        let expiry = slots.next_expiry().unwrap();
        if cancel {
            grant.cancel();
            slots.expire(Instant::now());
        } else {
            slots.expire(expiry);
        }
        assert!(slots.next_expiry().is_none());
        assert!(!slots.matches(&key));
        assert!(
            conn.fixture_proposal(&mut slots, &key, claim.clone(), CancellationToken::new())
                .is_err()
        );
        let Purpose::Redeem { reference, .. } = claim.purpose else {
            unreachable!()
        };
        let fresh = Request {
            snapshot: CommandId::new(),
            invocation: ToolInvocationId::new(),
            recipient: claim.from,
            purpose: Purpose::Selected(reference),
            ..claim
        };
        assert!(
            conn.fixture_proposal(&mut slots, &key, fresh, CancellationToken::new())
                .is_err()
        );
    }
}

#[tokio::test]
async fn interruption_after_one_challenge_byte_stops_without_more_input() {
    for case in 0..9 {
        let (mut slots, key, claim, mut conn, grant, _) = shared(false).await;
        let cancel = CancellationToken::new();
        let review = conn
            .fixture_proposal(&mut slots, &key, claim, cancel.clone())
            .unwrap();
        let first = review.challenge_for_fixture().as_bytes()[0];
        let view = view(120, 20);
        let changed = view.changed.clone();
        let (writer, source) = pair().unwrap();
        let mut reader = Input::new(&source).unwrap();
        {
            let prompt = review.confirm(&mut reader, view, |_| Ok(()));
            tokio::pin!(prompt);
            assert!(
                timeout(Duration::from_millis(12), &mut prompt)
                    .await
                    .is_err()
            );
            press(&writer, first);
            assert!(
                timeout(Duration::from_millis(12), &mut prompt)
                    .await
                    .is_err()
            );
            match case {
                0 => {
                    assert!(slots.revoke(&key));
                }
                1 => slots.clear(),
                2 => grant.cancel(),
                3 => changed.cancel(),
                4 => conn.revoke(),
                5 => cancel.cancel(),
                6 => slots.expire(Instant::now() + 3 * REVIEW_TIME),
                7 => slots.expire(slots.next_expiry().unwrap()),
                _ => {
                    let mut value = Buffer::new();
                    assert!(value.push(b"replacement"));
                    slots
                        .insert(
                            Edit {
                                remove_before: 0,
                                parts: vec![Part::Value(Syntax::Command, value)],
                            },
                            &[&key],
                            Instant::now() + REVIEW_TIME,
                            |_| Ok(()),
                        )
                        .unwrap();
                }
            }
            assert!(
                timeout(Duration::from_secs(2), prompt)
                    .await
                    .unwrap()
                    .is_err()
            );
        }
        assert!(reader.feedback() == Some(Feedback::Blocked));
    }
}

#[tokio::test]
async fn cancelled_before_draw_and_dropped_while_waiting_quarantine_input() {
    for cancelled in [true, false] {
        let (mut slots, key, claim, mut conn, grant, _) = shared(false).await;
        let review = conn
            .fixture_proposal(&mut slots, &key, claim, CancellationToken::new())
            .unwrap();
        let (_writer, source) = pair().unwrap();
        let mut reader = Input::new(&source).unwrap();
        if cancelled {
            grant.cancel();
        }
        let drawn = Cell::new(false);
        let prompt = review.confirm(&mut reader, view(120, 20), |_| {
            drawn.set(true);
            Ok(())
        });
        let result = timeout(Duration::from_millis(20), prompt).await;
        if cancelled {
            assert!(result.unwrap().is_err());
            assert!(!drawn.get());
        } else {
            assert!(result.is_err());
            assert!(drawn.get());
        }
        assert!(reader.feedback() == Some(Feedback::Blocked));
    }
}

#[tokio::test]
async fn narrow_prompts_wrap_without_clipping_and_resize_invalidates_approval() {
    let (mut slots, key, mut req, mut conn) = fixture();
    req.purpose = Purpose::Selected(conn.publish(&mut slots, &key, selection(&req)).unwrap());
    let owner = "a".repeat(39);
    let repo = "b".repeat(100);
    req.repository = Repository::new(&owner, &repo).unwrap();
    let label = slots.entries[key.index].as_ref().unwrap().label.clone();
    for height in [10, 30] {
        let review = conn
            .fixture_proposal(&mut slots, &key, req.clone(), CancellationToken::new())
            .unwrap();
        let (_writer, source) = pair().unwrap();
        let mut reader = Input::new(&source).unwrap();
        let view = view(40, height);
        let changed = view.changed.clone();
        let result = review
            .confirm(&mut reader, view, |rows| {
                assert!(height == 30 && rows.len() <= height);
                assert!(rows.iter().all(|row| row.len() < 40));
                let text = rows.concat();
                assert!(text.contains(&label));
                assert!(text.contains(&format!("{owner}/{repo}")));
                assert!(text.contains(&req.from.session.to_string()));
                changed.cancel();
                Ok(())
            })
            .await;
        assert_eq!(changed.is_cancelled(), height == 30);
        assert!(result.is_err() && reader.feedback() == Some(Feedback::Blocked));
    }
}

struct InvalidReply<'a> {
    live: &'a Responder,
    case: u8,
    cancel: CancellationToken,
}

impl LiveClaim for InvalidReply<'_> {
    async fn claim(self, message: Exchange) -> Result<Reply, Rejected> {
        let mut correlation = self.live.receive(message);
        let mut review = self.live.expected.clone();
        match self.case {
            0 => correlation = CommandId::new(),
            1 => review.snapshot = CommandId::new(),
            2 => review.from.lease.epoch += 1,
            3 => review.recipient.branch = BranchId::new(),
            4 => review.invocation = ToolInvocationId::new(),
            5 => review.recipient = child(review.from),
            6 => review.repository = Repository::new("other", "checks").unwrap(),
            7 => {
                review.purpose =
                    Purpose::Selected(Reference::new(CommandId::new(), std::num::NonZeroU64::MIN))
            }
            8 => review.recipient.assignment += 1,
            9 => return Ok(Reply::Recorded),
            10 => return Err(Rejected),
            11 => self.cancel.cancel(),
            _ => return std::future::pending().await,
        }
        Ok(Reply::Claimed {
            review: timed(review),
            correlation,
        })
    }
}

#[tokio::test]
async fn stale_or_missing_claim_after_tls_sends_zero_http_bytes() {
    for case in 0..13 {
        let (operation, slots, key, _connection, cancel) = reserved().await;
        let live = Responder::for_operation(&operation);
        let (destination, server) = fixture_channel();
        let client = operation.send(
            destination,
            InvalidReply {
                live: &live,
                case,
                cancel,
            },
        );
        let service = async {
            let mut peer = acceptor().accept(server).await.unwrap();
            match peer.read(&mut [0; 1]).await {
                Ok(0) => (),
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => (),
                _ => panic!("unexpected HTTP data or connection error"),
            }
        };
        let (result, ()) = timeout(CLAIM_TIME + Duration::from_secs(3), async {
            tokio::join!(client, service)
        })
        .await
        .unwrap();
        assert!(live.seen.get().is_some());
        assert_eq!(result.outcome, Outcome::Refused);
        assert!(result.finish.is_none());
        assert!(!slots.matches(&key));
    }
}

#[tokio::test]
async fn every_approval_press_can_be_interrupted_without_spending_the_slot() {
    for at in 0..=6 {
        for case in [
            "focus",
            "lost client",
            "idle detach",
            "paste",
            "resize",
            "disconnected",
            "expired",
            "raw",
            "repeat",
            "suffix",
            "withdrawn",
        ] {
            let (mut slots, key, req, mut conn) = fixture();
            let cancel = CancellationToken::new();
            let review = conn
                .fixture_proposal(&mut slots, &key, req, cancel.clone())
                .unwrap();
            let expected = format!("{}\r", review.challenge_for_fixture());
            let (writer, tty) = pair().unwrap();
            let mut input = Input::new(&tty).unwrap();
            let view = view(100, 20);
            let changed = view.changed.clone();
            let mut prompt = review.simulated(&mut input, view).unwrap();
            for code in expected.bytes().take(at) {
                press(&writer, code);
                assert!(
                    timeout(Duration::from_secs(2), prompt.advance())
                        .await
                        .unwrap()
                        .unwrap()
                        .is_none()
                );
            }
            let code = expected.as_bytes()[at];
            let key_bytes = format!("\x1b[{code}u");
            match case {
                "focus" => {
                    write(&writer, b"\x1b[O").unwrap();
                }
                "lost client" => {
                    prompt.lose_client(false);
                    press(&writer, code);
                }
                "idle detach" => prompt.lose_client(true),
                "paste" => {
                    write(&writer, format!("\x1b[200~{key_bytes}\x1b[201~").as_bytes()).unwrap();
                }
                "resize" => changed.cancel(),
                "disconnected" => conn.revoke(),
                "expired" => slots.expire(slots.next_expiry().unwrap()),
                "raw" => {
                    write(&writer, &[code]).unwrap();
                }
                "repeat" => {
                    write(&writer, format!("\x1b[{code};1:2u").as_bytes()).unwrap();
                }
                "suffix" => {
                    write(&writer, format!("{key_bytes}x").as_bytes()).unwrap();
                }
                "withdrawn" => cancel.cancel(),
                _ => unreachable!(),
            }
            let result = timeout(Duration::from_secs(2), prompt.advance())
                .await
                .unwrap();
            assert!(result.is_err(), "{case} at {at}");
            // A retained object cannot revive after its original decision.
            assert!(
                timeout(Duration::from_secs(2), prompt.advance())
                    .await
                    .unwrap()
                    .is_err()
            );
            drop(prompt);
            assert_eq!(input.feedback(), Some(Feedback::Blocked));
            if case != "disconnected" {
                conn.sweep(&mut slots).unwrap();
                assert!(!slots.matches(&key));
            }
        }
    }
}

#[tokio::test]
async fn split_paste_and_escape_cancellation_stay_with_the_reader() {
    use crate::{editor::Editor, keymap::Keymap, terminal::input::Reading};
    for paste in [true, false] {
        let (mut slots, key, req, mut conn) = fixture();
        let review = conn
            .fixture_proposal(&mut slots, &key, req, CancellationToken::new())
            .unwrap();
        let (writer, tty) = pair().unwrap();
        let mut input = Input::new(&tty).unwrap();
        let mut prompt = review.simulated(&mut input, view(100, 20)).unwrap();
        if paste {
            write(&writer, b"\x1b[200~").unwrap();
        } else {
            write(&writer, b"\x1b").unwrap();
        }
        assert!(
            timeout(Duration::from_secs(2), prompt.advance())
                .await
                .unwrap()
                .is_err()
        );
        drop(prompt);
        let keys = Keymap::test_bindings(&[]);
        let editor = Editor::new();
        if paste {
            input.displayed(0, true, &editor, &keys).unwrap();
            write(&writer, b"\x07synthetic-value\x1b[201~").unwrap();
            assert!(matches!(
                input.next(0, true, &editor, &keys).await.unwrap(),
                Reading::Blocked
            ));
        }
        assert_eq!(input.feedback(), Some(Feedback::Blocked));
        input.displayed(0, true, &editor, &keys).unwrap();
        write(&writer, b"\x07").unwrap();
        assert!(matches!(
            input.next(0, true, &editor, &keys).await.unwrap(),
            Reading::Redraw
        ));
        assert!(input.feedback().is_none());
    }
}
