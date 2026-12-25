//! Scripted frame failures on a dedicated Unix stream. No retries.
use super::*;
use quip_types::{ClientRequest, PROTOCOL_VERSION, ServerResponse};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::{UnixListener, UnixStream},
};

struct Peer(BufReader<UnixStream>);

// Advance only after the peer has received a request. The reply is late
// relative to the stated budget but well inside the transport timeout.
async fn delay_reply() {
    tokio::time::pause();
    tokio::time::advance(Duration::from_millis(250)).await;
    tokio::time::resume();
}

#[tokio::test]
async fn a_delayed_poll_cannot_start_entry_or_revive_the_same_request() {
    let (socket, mut peer) = Peer::pair().await;
    let (slots, key, req, owner) = fixture();
    let terminal = Terminal::fixture(socket, owner, slots);
    let responder = async {
        for remaining_ms in [100, MAX_REVIEW_MS] {
            let (id, message) = peer.receive().await;
            assert!(matches!(message, Exchange::Poll { .. }));
            if remaining_ms == 100 {
                delay_reply().await;
            }
            let mut review = timed(req.clone());
            review.remaining_ms = remaining_ms;
            peer.send(
                id,
                Reply::Pending {
                    review: Some(review),
                    retained: vec![],
                },
            )
            .await;
        }
        peer.closed().await;
    };
    let client = async {
        let (terminal, first) = terminal.poll().await.unwrap();
        assert!(first.is_none());
        let (mut terminal, second) = terminal.poll().await.unwrap();
        assert!(second.is_none());
        assert!(terminal.propose(&key, &req).is_err());
        assert!(terminal.slots.matches(&key));
    };
    timeout(Duration::from_secs(4), async {
        tokio::join!(client, responder)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_withdrawn_or_replaced_snapshot_cannot_restart_its_budget() {
    for replace in [false, true] {
        let (socket, _peer) = Peer::pair().await;
        let (slots, key, request, owner) = fixture();
        let mut terminal = Terminal::fixture(socket, owner, slots);
        let mut first = timed(request.clone());
        first.remaining_ms = 100;
        tokio::time::pause();
        let start = now();
        assert_eq!(
            terminal.observe(start, Some(first)).unwrap().as_ref(),
            Some(&request)
        );
        tokio::time::advance(Duration::from_millis(100)).await;
        assert!(terminal.current(&request).is_err());
        let replacement = replace.then(|| Request {
            snapshot: CommandId::new(),
            invocation: ToolInvocationId::new(),
            ..request.clone()
        });
        assert_eq!(
            terminal
                .observe(now(), replacement.clone().map(timed))
                .unwrap(),
            replacement
        );
        assert!(
            terminal
                .observe(now(), Some(timed(request.clone())))
                .is_err()
        );
        assert!(terminal.propose(&key, &request).is_err());
        tokio::time::resume();
    }
}

#[tokio::test]
async fn a_full_snapshot_history_never_evicts_the_first_id() {
    use super::super::super::transport::MAX_SNAPSHOTS;
    let (socket, _peer) = Peer::pair().await;
    let (slots, _key, first, owner) = fixture();
    let mut terminal = Terminal::fixture(socket, owner, slots);
    let mut current = first.clone();
    for _ in 0..MAX_SNAPSHOTS {
        assert!(
            terminal
                .observe(now(), Some(timed(current.clone())))
                .unwrap()
                .is_some()
        );
        current.snapshot = CommandId::new();
    }
    assert!(terminal.observe(now(), Some(timed(current))).is_err());
    assert!(terminal.observe(now(), Some(timed(first))).is_err());
}

#[tokio::test]
async fn selection_and_prompt_polls_drop_the_socket_on_the_observed_deadline() {
    use crate::terminal::input::{ReviewClient, ReviewWaitError};
    for (selecting, disconnect) in [(true, false), (false, false), (true, true)] {
        let (socket, mut peer) = Peer::pair().await;
        let (slots, key, request, owner) = fixture();
        let mut terminal = Terminal::fixture(socket, owner, slots);
        let mut short = timed(request.clone());
        short.remaining_ms = 1500;
        terminal.observe(now(), Some(short)).unwrap();
        terminal
            .observe(now(), Some(timed(request.clone())))
            .unwrap();
        let _review = (!selecting).then(|| terminal.propose(&key, &request).unwrap());
        let (stream, _service) = tokio::io::duplex(16);
        let client = ReviewClient::connected(terminal, request.from.branch, stream);
        let wait = async {
            if selecting {
                let (send, choice) = tokio::sync::oneshot::channel();
                send.send(true).unwrap();
                client.choose(request, choice).await.map(|_| ())
            } else {
                client
                    .until_change(&request, std::future::pending::<()>())
                    .await
                    .map(|_| ())
            }
        };
        let stall = async {
            let (_, message) = peer.receive().await;
            assert!(matches!(message, Exchange::Poll { .. }));
            if disconnect {
                return peer.closed().await;
            }
            // Advance only after the actual poll is outstanding. An
            // abandoned reply must have no reader or follow-up exchange.
            tokio::time::pause();
            tokio::time::advance(Duration::from_millis(1600)).await;
            tokio::time::resume();
            assert_eq!(
                timeout(Duration::from_millis(500), peer.0.read(&mut [0; 1]))
                    .await
                    .unwrap()
                    .unwrap(),
                0
            );
        };
        let (result, ()) = timeout(Duration::from_secs(4), async { tokio::join!(wait, stall) })
            .await
            .unwrap();
        assert_eq!(
            result,
            Err(if disconnect {
                ReviewWaitError::Rejected
            } else {
                ReviewWaitError::Expired
            })
        );
        assert!(key.owner.upgrade().is_none());
    }
}

#[tokio::test]
async fn primary_loss_interrupts_a_stalled_approval_poll_and_closes_the_socket() {
    use crate::terminal::input::ReviewWaitError;
    let (socket, mut peer) = Peer::pair().await;
    let (slots, key, request, mut owner) = fixture();
    let primary = CancellationToken::new();
    owner.cancelled = primary.child_token();
    let mut terminal = Terminal::fixture(socket, owner, slots);
    terminal
        .observe(now(), Some(timed(request.clone())))
        .unwrap();
    let _review = terminal.propose(&key, &request).unwrap();
    let wait = terminal.until_change(&request, std::future::pending::<()>());
    let stall = async {
        let (_, message) = peer.receive().await;
        assert!(matches!(message, Exchange::Poll { .. }));
        primary.cancel();
        // Withhold the reply and keep the peer open. Only cancellation
        // should close the connection before the three-second poll timeout.
        assert_eq!(
            timeout(Duration::from_secs(1), peer.0.read(&mut [0; 1]))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    };
    let (result, ()) = timeout(Duration::from_secs(4), async { tokio::join!(wait, stall) })
        .await
        .unwrap();
    assert!(matches!(result, Err(ReviewWaitError::Rejected)));
    assert!(key.owner.upgrade().is_none());
}

#[tokio::test]
async fn shorter_polls_interrupt_a_visible_challenge_and_block_late_enter() {
    let (socket, _peer) = Peer::pair().await;
    let (slots, key, req, owner) = fixture();
    let mut terminal = Terminal::fixture(socket, owner, slots);
    assert!(terminal.propose(&key, &req).is_err());
    terminal.observe(now(), Some(timed(req.clone()))).unwrap();
    let review = terminal.propose(&key, &req).unwrap();
    let challenge = review.challenge_for_fixture().to_owned();
    let (writer, tty) = pair().unwrap();
    let mut input = Input::new(&tty).unwrap();
    let mut prompt = review.simulated(&mut input, view(140, 20)).unwrap();
    for byte in challenge.bytes() {
        press(&writer, byte);
        assert!(prompt.advance().await.unwrap().is_none());
    }
    let approval = terminal.owner.pending.as_ref().unwrap().approval.clone();
    tokio::time::pause();
    let wake = approval.interrupted();
    tokio::pin!(wake);
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(wake.as_mut().poll(&mut cx).is_pending());
    let started = now();
    let mut shorter = timed(req.clone());
    shorter.remaining_ms = 200;
    terminal.observe(started, Some(shorter)).unwrap();
    terminal.observe(started, Some(timed(req.clone()))).unwrap();
    assert_eq!(approval.end(), started + Duration::from_millis(200));
    assert!(wake.as_mut().poll(&mut cx).is_pending());
    tokio::time::advance(Duration::from_millis(200)).await;
    press(&writer, 13);
    assert!(prompt.advance().await.is_err());
    timeout(Duration::from_millis(10), &mut wake).await.unwrap();
    terminal.owner.sweep(&mut terminal.slots).unwrap();
    assert!(!terminal.slots.matches(&key));
}

#[tokio::test]
async fn the_first_poll_limits_a_value_entered_much_later() {
    let (socket, _peer) = Peer::pair().await;
    let (slots, key, req, owner) = fixture();
    let mut terminal = Terminal::fixture(socket, owner, slots);
    tokio::time::pause();
    let started = now();
    let mut first = timed(req.clone());
    first.remaining_ms = 2000;
    terminal.observe(started, Some(first)).unwrap();
    tokio::time::advance(Duration::from_millis(1750)).await;
    terminal.slots.entries[key.index].as_mut().unwrap().expires = now() + REVIEW_TIME;
    terminal.observe(now(), Some(timed(req.clone()))).unwrap();
    let _review = terminal.propose(&key, &req).unwrap();
    let pending = terminal.owner.pending.as_ref().unwrap();
    assert_eq!(pending.approval.end(), started + Duration::from_secs(2));
    tokio::time::advance(Duration::from_millis(250)).await;
    assert!(!pending.approval.active());
}

#[tokio::test]
async fn expiry_after_http_dispatch_has_an_uncertain_result_without_a_second_request() {
    let (operation, slots, key, _connection, _cancel) = reserved().await;
    let mut live = Responder::for_operation(&operation);
    live.remaining_ms = 1000;
    let (destination, stream) = fixture_channel();
    let service = async {
        let mut tls = request_received(stream).await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(!matches!(tls.read(&mut [0; 1]).await, Ok(n) if n > 0));
    };
    let (completion, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(operation.send(destination, &live), service)
    })
    .await
    .unwrap();
    assert_eq!(completion.outcome, Outcome::Uncertain);
    assert_eq!(completion.finish, Some(live.finish(Outcome::Uncertain)));
    assert!(!slots.matches(&key));
}

#[tokio::test]
async fn withdrawal_after_a_confirmation_key_preserves_the_other_value_for_a_new_request() {
    use crate::{
        editor::Editor,
        keymap::Keymap,
        terminal::input::{Field, Reading, ReviewClient},
    };
    let (socket, mut peer) = Peer::pair().await;
    let first = request();
    let mut second = first.clone();
    second.snapshot = CommandId::new();
    second.invocation = ToolInvocationId::new();
    let attachment = CommandId::new();
    let (owner, slots) = Connection::attach(first.from.session, true, attachment);
    let (stream, service) = tokio::io::duplex(32 * 1024);
    let mut terminal = Terminal::fixture(socket, owner, slots);
    terminal.observe(now(), Some(timed(first.clone()))).unwrap();
    let mut client = ReviewClient::connected(terminal, first.from.branch, stream);
    let responder = async {
        // The first poll withdraws the visible review. The very next
        // message must be a fresh poll, with no decline or stale claim.
        for review in [None, Some(timed(second.clone()))] {
            let (id, action) = peer.receive().await;
            assert_eq!(
                action,
                Exchange::Poll {
                    attachment,
                    references: Vec::new()
                }
            );
            peer.send(
                id,
                Reply::Pending {
                    retained: Vec::new(),
                    review,
                },
            )
            .await;
        }
        let (id, correlation) = peer.claim(attachment, &second).await;
        peer.send(
            id,
            Reply::Claimed {
                review: timed(second.clone()),
                correlation,
            },
        )
        .await;
        let (id, action) = peer.receive().await;
        assert_eq!(
            action,
            Exchange::Finish {
                attachment,
                snapshot: second.snapshot,
                correlation,
                outcome: Outcome::Passed
            }
        );
        peer.send(id, Reply::Recorded).await;
        peer.closed().await;
    };
    let interact = async {
        let (writer, tty) = pair().unwrap();
        let mut input = Input::new(&tty).unwrap();
        let keys = Keymap::test_bindings(&[]);
        let mut editor = Editor::new();
        let mut field = Field::default();
        let paste = b"\x1b[200~secret`withdrawn`secret`synthetic-value`\x1b[201~";
        assert_eq!(write(&writer, paste).unwrap(), paste.len());
        assert!(matches!(
            input.next(1, true, &editor, &keys).await.unwrap(),
            Reading::Redraw
        ));
        let Reading::Edit(edit) = input.next(1, true, &editor, &keys).await.unwrap() else {
            panic!("expected sealed edit")
        };
        field
            .apply(&mut editor, edit, Instant::now() + REVIEW_TIME)
            .unwrap();
        input.displayed(1, true, &editor, &keys).unwrap();
        let choices = field.choices(&editor);
        assert_eq!(choices.len(), 2);
        let review = client
            .prepare(&first, &mut field, &mut editor, &choices[0])
            .unwrap();
        let initial = review.challenge_for_fixture().as_bytes()[0];
        let mut prompt = review.simulated(&mut input, view(150, 22)).unwrap();
        press(&writer, initial);
        assert!(prompt.advance().await.unwrap().is_none());
        let (client, outcome) = client
            .until_change(&first, async move { prompt.advance().await })
            .await
            .unwrap();
        assert!(outcome.is_none());
        assert!(input.feedback() == Some(Feedback::Blocked));
        input.displayed(1, true, &editor, &keys).unwrap();
        assert_eq!(write(&writer, b"\x07").unwrap(), 1);
        assert!(matches!(
            input.next(1, true, &editor, &keys).await.unwrap(),
            Reading::Redraw
        ));
        assert!(input.idle().unwrap());
        let (mut client, request) = client.listen().await.unwrap();
        assert_eq!(request, second);
        let remaining = field.choices(&editor);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].label(), choices[1].label());
        let review = client
            .prepare(&request, &mut field, &mut editor, &remaining[0])
            .unwrap();
        assert!(editor.is_empty() && !field.live());
        let accepted = consent(review).await;
        drop(client.execute(accepted).await.unwrap());
    };
    let serve = async {
        let mut service = request_received(service).await;
        respond_ok(&mut service).await;
    };
    timeout(Duration::from_secs(6), async {
        tokio::join!(interact, responder, serve)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_withdrawn_proposal_preserves_the_socket_and_unused_local_value() {
    let (socket, mut peer) = Peer::pair().await;
    let (slots, key, req, owner) = fixture();
    let mut terminal = Terminal::fixture(socket, owner, slots);
    terminal.observe(now(), Some(timed(req.clone()))).unwrap();
    let responder = async {
        for _ in 0..2 {
            let (id, message) = peer.receive().await;
            assert!(matches!(message, Exchange::Poll { .. }));
            peer.send(
                id,
                Reply::Pending {
                    review: None,
                    retained: vec![],
                },
            )
            .await;
        }
    };
    let client = async {
        let (terminal, decision) = terminal
            .until_change(&req, std::future::pending::<bool>())
            .await
            .unwrap();
        assert_eq!(decision, None);
        let (terminal, current) = terminal.poll().await.unwrap();
        assert!(current.is_none() && terminal.slots.matches(&key));
    };
    timeout(Duration::from_secs(3), async {
        tokio::join!(client, responder)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn malformed_or_inconsistent_retention_drops_the_attachment() {
    for kind in [
        "other_actor",
        "duplicate",
        "invented_offer",
        "missing",
        "too_many",
    ] {
        let (socket, mut peer) = Peer::pair().await;
        let (mut slots, key, mut req, mut owner) = fixture();
        let selection = selection(&req);
        let reference = owner.publish(&mut slots, &key, selection).unwrap();
        req.purpose = Purpose::Selected(reference.clone());
        let mut retained = vec![Retained {
            reference,
            selection,
            offer: None,
        }];
        match kind {
            "other_actor" => retained[0].selection.recipient = child(req.from),
            "duplicate" => retained.push(retained[0].clone()),
            "invented_offer" => retained[0].offer = Some(ToolInvocationId::new()),
            "missing" => retained.clear(),
            "too_many" => {
                for _ in 0..16 {
                    retained.push(Retained {
                        reference: Reference::new(CommandId::new(), std::num::NonZeroU64::MIN),
                        selection,
                        offer: None,
                    });
                }
            }
            _ => unreachable!(),
        }
        let terminal = Terminal::fixture(socket, owner, slots);
        let responder = async {
            let (id, _) = peer.receive().await;
            let review = (kind == "missing").then(|| timed(req));
            peer.send(id, Reply::Pending { review, retained }).await;
        };
        let (result, ()) = tokio::join!(terminal.poll(), responder);
        assert!(result.is_err(), "{kind}");
        assert!(key.identity.upgrade().is_none());
        peer.closed().await;
    }
}

#[tokio::test]
async fn a_grant_cannot_be_downgraded_or_reassigned_by_a_poll() {
    let (mut slots, key, mut offer, mut owner) = fixture();
    offer.recipient = child(offer.from);
    let selection = selection(&offer);
    let reference = owner.publish(&mut slots, &key, selection).unwrap();
    offer.purpose = Purpose::Offer(reference.clone());
    approve_offer(
        &mut owner,
        &mut slots,
        &key,
        offer.clone(),
        CancellationToken::new(),
    )
    .await;
    for id in [None, Some(ToolInvocationId::new())] {
        let record = Retained {
            reference: reference.clone(),
            selection,
            offer: id,
        };
        assert!(owner.reconcile(&mut slots, &[record], None).is_err());
    }
    let record = Retained {
        reference,
        selection,
        offer: Some(offer.invocation),
    };
    owner
        .reconcile(&mut slots, &[record], Some(&redeem(&offer)))
        .unwrap();
    assert!(slots.matches(&key));
    owner.reconcile(&mut slots, &[], None).unwrap();
    assert!(!slots.matches(&key));
}

#[tokio::test]
async fn rapid_redraws_cannot_postpone_revocation() {
    let (socket, mut peer) = Peer::pair().await;
    let (mut slots, key, req, mut owner) = fixture();
    let reference = owner.publish(&mut slots, &key, selection(&req)).unwrap();
    let attachment = owner.attachment;
    let mut terminal = Terminal::fixture(socket, owner, slots);
    let wait = async {
        while terminal.slots.matches(&key) {
            let (next, review) = terminal
                .idle(sleep(Duration::from_millis(30)))
                .await
                .unwrap();
            assert!(review.is_none());
            terminal = next;
        }
    };
    let withdraw = async {
        let (id, action) = peer.receive().await;
        assert_eq!(
            action,
            Exchange::Poll {
                attachment,
                references: vec![reference]
            }
        );
        peer.send(
            id,
            Reply::Pending {
                retained: Vec::new(),
                review: None,
            },
        )
        .await;
    };
    timeout(Duration::from_secs(2), async {
        tokio::join!(wait, withdraw)
    })
    .await
    .unwrap();
    assert!(key.identity.upgrade().is_none());
}

#[tokio::test]
async fn expiry_during_a_slow_poll_declines_only_the_unanswerable_review() {
    let (socket, mut peer) = Peer::pair().await;
    let (mut slots, key, mut req, mut owner) = fixture();
    let selection = selection(&req);
    let reference = owner.publish(&mut slots, &key, selection).unwrap();
    let mut value = Buffer::new();
    assert!(value.push(b"synthetic"));
    let other = slots
        .insert(
            Edit {
                remove_before: 0,
                parts: vec![Part::Value(Syntax::Command, value)],
            },
            &[],
            Instant::now() + REVIEW_TIME,
            |_| Ok(()),
        )
        .unwrap()
        .keys
        .pop()
        .unwrap();
    let second = owner.publish(&mut slots, &other, selection).unwrap();
    let attachment = owner.attachment;
    let expiry = Instant::now() + Duration::from_millis(120);
    slots.entries[key.index].as_mut().unwrap().expires = expiry;
    let terminal = Terminal::fixture(socket, owner, slots);
    let record = |reference| Retained {
        reference,
        selection,
        offer: None,
    };
    let responder = async {
        let (id, action) = peer.receive().await;
        assert_eq!(
            action,
            Exchange::Poll {
                attachment,
                references: vec![reference.clone(), second.clone()]
            }
        );
        tokio::time::sleep_until((expiry + Duration::from_millis(40)).into()).await;
        assert!(key.identity.upgrade().is_none());
        req.purpose = Purpose::Selected(reference.clone());
        peer.send(
            id,
            Reply::Pending {
                retained: vec![record(reference), record(second.clone())],
                review: Some(timed(req.clone())),
            },
        )
        .await;
        let (id, action) = peer.receive().await;
        assert_eq!(
            action,
            Exchange::Decline {
                attachment,
                snapshot: req.snapshot,
                reason: quip_types::secret_use::NonUse::Unavailable
            }
        );
        peer.send(id, Reply::Recorded).await;
    };
    let (result, ()) = tokio::join!(terminal.poll(), responder);
    let (terminal, review) = result.unwrap();
    assert!(review.is_none() && !terminal.slots.matches(&key) && terminal.slots.matches(&other));
    let check = async {
        let (id, action) = peer.receive().await;
        assert_eq!(
            action,
            Exchange::Poll {
                attachment,
                references: vec![second.clone()]
            }
        );
        peer.send(
            id,
            Reply::Pending {
                retained: vec![record(second)],
                review: None,
            },
        )
        .await;
    };
    let (result, ()) = tokio::join!(terminal.poll(), check);
    assert!(result.unwrap().0.slots.matches(&other));
}

#[tokio::test]
async fn drafting_another_value_keeps_the_original_slots_under_idle_review() {
    for entry in [false, true] {
        let (socket, mut peer) = Peer::pair().await;
        let (mut slots, key, request, mut owner) = fixture();
        owner
            .publish(&mut slots, &key, selection(&request))
            .unwrap();
        let mut terminal = Terminal::fixture(socket, owner, slots);
        if entry {
            terminal
                .observe(now(), Some(timed(request.clone())))
                .unwrap();
        }
        let ready = CancellationToken::new();
        let capture = |field| async {
            let input = fixture_entry(
                request.from.root,
                request.from.branch,
                field,
                false,
                pair().unwrap(),
            )
            .await;
            ready.cancelled().await;
            input
        };
        let reading = async {
            if entry {
                let (terminal, new, _) = terminal
                    .entry(&request, capture, |ui| ui.editor())
                    .await
                    .unwrap();
                assert!(terminal.slots.matches(&new));
                assert!(!terminal.slots.matches(&key));
            } else {
                let (draft, _) = terminal.draft(capture, |ui| ui.editor()).await.unwrap();
                let (terminal, keys) = draft.publish(selection(&request)).await.unwrap();
                assert_eq!(keys.len(), 1);
                assert!(terminal.slots.matches(&keys[0]));
                assert!(!terminal.slots.matches(&key));
            }
        };
        let check = async {
            for turn in 0..3 {
                let (id, poll) = peer.receive().await;
                assert!(matches!(poll, Exchange::Poll { .. }));
                if turn == 1 {
                    assert!(key.identity.upgrade().is_none());
                    ready.cancel();
                }
                peer.send(
                    id,
                    Reply::Pending {
                        retained: vec![],
                        review: entry.then(|| timed(request.clone())),
                    },
                )
                .await;
            }
            if !entry {
                let (id, message) = peer.receive().await;
                assert!(matches!(message, Exchange::Publish { .. }));
                peer.send(id, Reply::Published).await;
            }
        };
        timeout(Duration::from_secs(6), async {
            tokio::join!(reading, check)
        })
        .await
        .unwrap();
    }
}

impl Peer {
    async fn pair() -> (Client, Self) {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path(), dir.path()).unwrap();
        let listener = UnixListener::bind(paths.socket()).unwrap();
        let socket = Client::connect(&paths).await.unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        (socket, Self(BufReader::new(stream)))
    }

    async fn receive(&mut self) -> (CommandId, Exchange) {
        let mut line = String::new();
        assert!(self.0.read_line(&mut line).await.unwrap() > 0);
        assert!(!line.contains("synthetic-value"));
        let frame: ClientRequest = serde_json::from_str(&line).unwrap();
        assert_eq!(frame.version, PROTOCOL_VERSION);
        let ClientAction::SecretReview(action) = frame.action else {
            panic!("unexpected action")
        };
        (frame.request_id, *action)
    }

    async fn send(&mut self, request_id: CommandId, reply: Reply) {
        let frame = ServerResponse {
            version: PROTOCOL_VERSION,
            request_id,
            result: Ok(ServerResult::SecretReview(Box::new(reply))),
        };
        let mut response = serde_json::to_vec(&frame).unwrap();
        response.push(b'\n');
        self.0.get_mut().write_all(&response).await.unwrap();
    }

    async fn closed(&mut self) {
        self.0.get_mut().shutdown().await.unwrap();
        assert_eq!(self.0.read(&mut [0; 1]).await.unwrap(), 0);
    }

    async fn claim(&mut self, attachment: CommandId, request: &Request) -> (CommandId, CommandId) {
        let (id, action) = self.receive().await;
        let Exchange::Claim {
            attachment: a,
            snapshot,
            correlation,
        } = action
        else {
            panic!("missing claim")
        };
        assert_eq!((a, snapshot), (attachment, request.snapshot));
        (id, correlation)
    }
}

#[tokio::test]
async fn an_expiring_slot_closes_the_socket_during_a_missing_decline_receipt() {
    let (socket, mut peer) = Peer::pair().await;
    let (mut slots, key, req, owner) = fixture();
    slots.entries[key.index].as_mut().unwrap().expires =
        Instant::now() + Duration::from_millis(100);
    let terminal = Terminal::fixture(socket, owner, slots);
    let silence = async {
        let (_, frame) = peer.receive().await;
        assert!(matches!(frame, Exchange::Decline { snapshot, .. } if snapshot == req.snapshot));
        assert_eq!(peer.0.read(&mut [0]).await.unwrap(), 0);
    };
    let decline = terminal.decline(req.snapshot, quip_types::secret_use::NonUse::Declined);
    let (result, ()) = timeout(Duration::from_secs(1), async {
        tokio::join!(decline, silence)
    })
    .await
    .unwrap();
    assert!(result.is_err());
    assert!(key.identity.upgrade().is_none());
}

#[tokio::test]
async fn no_offer_survives_a_lost_or_mismatched_receipt() {
    for case in [
        "recorded",
        "late_claim",
        "wrong_claim",
        "lost_receipt",
        "wrong_receipt",
    ] {
        let (socket, mut peer) = Peer::pair().await;
        let (mut slots, key, mut offer, mut owner) = fixture();
        offer.recipient = child(offer.from);
        offer.purpose = Purpose::Offer(owner.publish(&mut slots, &key, selection(&offer)).unwrap());
        let decision = confirm(
            &mut owner,
            &mut slots,
            &key,
            offer.clone(),
            CancellationToken::new(),
        )
        .await;
        let attachment = owner.attachment;
        let terminal = Terminal::fixture(socket, owner, slots);
        let responder = async {
            let (id, correlation) = peer.claim(attachment, &offer).await;
            let mut review = timed(offer.clone());
            if case == "late_claim" {
                review.remaining_ms = 100;
                delay_reply().await;
            }
            let reply = Reply::Claimed {
                review,
                correlation: if case == "wrong_claim" {
                    CommandId::new()
                } else {
                    correlation
                },
            };
            peer.send(id, reply).await;
            if matches!(case, "wrong_claim" | "late_claim") {
                return peer.closed().await;
            }
            let (id, finish) = peer.receive().await;
            assert_eq!(
                finish,
                Exchange::Finish {
                    attachment,
                    snapshot: offer.snapshot,
                    correlation,
                    outcome: Outcome::Offered
                }
            );
            if case == "lost_receipt" {
                return peer.closed().await;
            }
            peer.send(
                if case == "wrong_receipt" {
                    CommandId::new()
                } else {
                    id
                },
                Reply::Recorded,
            )
            .await;
        };
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(terminal.offer(decision), responder)
        })
        .await
        .unwrap();
        if case == "recorded" {
            let mut terminal = result.unwrap();
            assert!(
                terminal
                    .owner
                    .fixture_proposal(
                        &mut terminal.slots,
                        &key,
                        redeem(&offer),
                        CancellationToken::new()
                    )
                    .is_ok()
            );
        } else {
            assert!(result.is_err());
            assert!(key.owner.upgrade().is_none());
        }
    }
}

#[tokio::test]
async fn interrupted_or_superseded_polls_retire_the_entry_and_wake_the_prompt() {
    for case in ["interrupted", "withdrawn", "superseded"] {
        let (socket, mut peer) = Peer::pair().await;
        let (mut slots, key, mut request, mut owner) = fixture();
        let review = owner
            .fixture_proposal(&mut slots, &key, request.clone(), CancellationToken::new())
            .unwrap();
        let attachment = owner.attachment;
        let terminal = Terminal::fixture(socket, owner, slots);
        let (writer, source) = pair().unwrap();
        let mut reader = Input::new(&source).unwrap();
        let first = review.challenge_for_fixture().as_bytes()[0];
        {
            let prompt = review.confirm(&mut reader, view(150, 22), |_| Ok(()));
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
            let mut poll = Box::pin(terminal.poll());
            let (id, action) = tokio::select! {
                _ = &mut poll => panic!("poll completed without acknowledgement"),
                frame = peer.receive() => frame,
            };
            assert_eq!(
                action,
                Exchange::Poll {
                    attachment,
                    references: Vec::new()
                }
            );
            if case == "interrupted" {
                drop(poll);
                assert!(key.owner.upgrade().is_none());
            } else {
                request.snapshot = CommandId::new();
                let review = (case == "superseded").then(|| timed(request.clone()));
                peer.send(
                    id,
                    Reply::Pending {
                        review,
                        retained: Vec::new(),
                    },
                )
                .await;
                let (mut terminal, _) = poll.await.unwrap();
                assert!(!terminal.slots.matches(&key));
                assert!(
                    terminal
                        .owner
                        .fixture_proposal(
                            &mut terminal.slots,
                            &key,
                            request,
                            CancellationToken::new()
                        )
                        .is_err()
                );
            }
            assert!(
                timeout(Duration::from_millis(500), prompt)
                    .await
                    .unwrap()
                    .is_err()
            );
        }
        assert!(reader.feedback() == Some(Feedback::Blocked));
        peer.closed().await;
    }
}

#[tokio::test]
async fn interrupted_execution_never_replays_or_changes_a_claim_into_a_decline() {
    for case in [
        "late_entry_claim",
        "late_redeem_claim",
        "lost_claim",
        "revoked_claim",
        "lost_check",
        "wrong_check",
        "revoked_check",
        "lost_finish",
        "wrong_finish",
    ] {
        timeout(Duration::from_secs(6), fail_exchange(case))
            .await
            .unwrap_or_else(|_| panic!("fixture timed out: {case}"));
    }
}

async fn fail_exchange(case: &str) {
    let (socket, mut peer) = Peer::pair().await;
    let (mut slots, key, request, mut owner) = if case == "late_redeem_claim" {
        let (slots, key, request, owner, _, _) = shared(false).await;
        (slots, key, request, owner)
    } else {
        fixture()
    };
    let cancel = CancellationToken::new();
    let decision = confirm(
        &mut owner,
        &mut slots,
        &key,
        request.clone(),
        cancel.clone(),
    )
    .await;
    let attachment = owner.attachment;
    let terminal = Terminal::fixture(socket, owner, slots);
    let (destination, stream) = fixture_channel();
    let snapshot = request.snapshot;
    let client = terminal.execute(decision, destination);
    let responder = async {
        let (id, correlation) = peer.claim(attachment, &request).await;
        match case {
            "lost_claim" => return peer.closed().await,
            "revoked_claim" => {
                cancel.cancel();
                assert_eq!(peer.0.read(&mut [0; 1]).await.unwrap(), 0);
                return;
            }
            _ => {}
        }
        let mut review = timed(request.clone());
        if case.starts_with("late_") {
            review.remaining_ms = 100;
            delay_reply().await;
        }
        peer.send(
            id,
            Reply::Claimed {
                review,
                correlation,
            },
        )
        .await;
        if case.starts_with("late_") {
            return peer.closed().await;
        }
        let (id, action) = peer.receive().await;
        if case.ends_with("_check") {
            assert_eq!(
                action,
                Exchange::Check {
                    attachment,
                    snapshot,
                    correlation
                }
            );
            if case == "revoked_check" {
                cancel.cancel();
                assert_eq!(peer.0.read(&mut [0; 1]).await.unwrap(), 0);
                return;
            }
            if case == "wrong_check" {
                peer.send(
                    id,
                    Reply::Active {
                        snapshot,
                        correlation: CommandId::new(),
                    },
                )
                .await;
            }
        } else {
            assert_eq!(
                action,
                Exchange::Finish {
                    attachment,
                    snapshot,
                    correlation,
                    outcome: Outcome::Passed
                }
            );
            if case == "wrong_finish" {
                peer.send(CommandId::new(), Reply::Recorded).await;
            }
        }
        peer.closed().await;
    };
    let service = async {
        if case.ends_with("_claim") {
            let mut tls = acceptor().accept(stream).await.unwrap();
            assert!(!matches!(tls.read(&mut [0;1]).await,Ok(n) if n>0));
        } else {
            let mut tls = request_received(stream).await;
            if case.ends_with("_finish") {
                let body = r#"{"workflow_runs":[{"status":"completed","conclusion":"success"}]}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                tls.write_all(response.as_bytes()).await.unwrap();
                tls.shutdown().await.unwrap();
            }
            assert!(!matches!(tls.read(&mut [0;1]).await,Ok(n) if n>0));
        }
    };
    let (result, (), ()) = tokio::join!(client, responder, service);
    assert!(result.is_err() && key.owner.upgrade().is_none());
}

#[tokio::test]
async fn withdrawn_request_drops_the_composer_table_during_or_after_entry() {
    for delayed in [true, false] {
        let request = request();
        let attachment = CommandId::new();
        let (owner, slots) = Connection::attach(request.from.root, true, attachment);
        let retained = Arc::downgrade(&owner.owner);
        let (socket, mut peer) = Peer::pair().await;
        let mut terminal = Terminal::fixture(socket, owner, slots);
        terminal
            .observe(now(), Some(timed(request.clone())))
            .unwrap();
        let capture = terminal.entry(
            &request,
            |field| async {
                let field = fixture_entry(
                    request.from.root,
                    request.from.branch,
                    field,
                    false,
                    pair().unwrap(),
                )
                .await;
                if delayed {
                    std::future::pending::<()>().await;
                }
                field
            },
            |ui| ui.editor(),
        );
        let withdraw = async {
            let (id, action) = peer.receive().await;
            assert_eq!(
                action,
                Exchange::Poll {
                    attachment,
                    references: Vec::new()
                }
            );
            peer.send(
                id,
                Reply::Pending {
                    review: None,
                    retained: Vec::new(),
                },
            )
            .await;
            peer.closed().await;
        };
        let (outcome, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(capture, withdraw)
        })
        .await
        .unwrap();
        assert!(outcome.is_err());
        assert!(retained.upgrade().is_none());
    }
}
