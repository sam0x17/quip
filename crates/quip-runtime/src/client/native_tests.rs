//! Synthetic local socket pairs only. No daemon, launch files or stored profile.
use super::*;
use quip_types::secret_use::{Exchange, NativeBatch, NativeEntry, Reference, Reply};
use std::{num::NonZeroU64, sync::Arc};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

type Peer = BufReader<UnixStream>;
const VALUES: &[&[u8]] = &[b"one\n", "☂".as_bytes()];

fn pair() -> (Client, Peer, Arc<()>) {
    let (socket, peer) = UnixStream::pair().unwrap();
    let guard = Arc::new(());
    let mut client = Client {
        stream: Some(BufReader::new(socket)),
        paths: RuntimePaths::new("/synthetic/state", "/synthetic/config").unwrap(),
        tool_process: false,
        review: None,
    };
    client.hold_review_binding(guard.clone());
    assert_eq!(client.local_review_peer(), Some(std::process::id()));
    (client, BufReader::new(peer), guard)
}

fn batch() -> NativeBatch {
    let mut offset = 0;
    let entries = VALUES
        .iter()
        .map(|value| {
            let entry = NativeEntry {
                reference: Reference::new(CommandId::new(), NonZeroU64::MIN),
                offset,
                length: value.len() as u32,
            };
            offset += entry.reference.label().len() as u32;
            entry
        })
        .collect();
    NativeBatch {
        attachment: CommandId::new(),
        batch: CommandId::new(),
        command: CommandId::new(),
        run: RunId::new(),
        root: SessionId::new(),
        branch: BranchId::new(),
        revision: 3,
        prompt: NodeId::new(),
        entries,
    }
}

async fn received(peer: &mut Peer, expected: Exchange) -> CommandId {
    let frame = framing::read_frame(peer).await.unwrap().unwrap();
    let request: ClientRequest = serde_json::from_slice(&frame).unwrap();
    assert_eq!(request.version, PROTOCOL_VERSION);
    assert!(matches!(request.action, ClientAction::SecretReview(action) if *action == expected));
    request.request_id
}

async fn receive_stage(peer: &mut Peer, batch: &NativeBatch) -> ServerResponse {
    let request_id = received(
        peer,
        Exchange::StageNative {
            batch: Box::new(batch.clone()),
        },
    )
    .await;
    ServerResponse {
        version: PROTOCOL_VERSION,
        request_id,
        result: Ok(ServerResult::SecretReview(Box::new(Reply::ReceiveNative {
            batch: Box::new(batch.clone()),
        }))),
    }
}

async fn receive_bodies(peer: &mut Peer, batch: &NativeBatch) {
    let reply = receive_stage(peer, batch).await;
    framing::write_frame(peer.get_mut(), &reply).await.unwrap();
    let mut raw = [0; 7];
    peer.read_exact(&mut raw).await.unwrap();
    assert_eq!(&raw, "one\n☂".as_bytes());
}

async fn closed(client: &Client, peer: &mut Peer, guard: &Arc<()>) {
    assert!(client.needs_reconnect());
    assert_eq!(Arc::strong_count(guard), 1);
    // No unacknowledged body or other request went out on this connection.
    assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
}

#[tokio::test]
async fn native_stage_validates_all_bodies_before_sending_any_frame() {
    let batch = batch();
    let invalid: &[&[&[u8]]] = &[
        &[],
        &[b"one\n"],
        &[b"one\n", b"too long"],
        &[b"one\n", b"a\0b"],
        &[b"one\n", b"a\xffb"],
    ];
    for values in invalid {
        let (mut client, mut peer, guard) = pair();
        assert!(
            client
                .stage_native(&batch, values, || std::future::ready(true))
                .await
                .is_err()
        );
        closed(&client, &mut peer, &guard).await;
    }
}

#[tokio::test]
async fn native_stage_requires_correlated_exact_echo_before_sending_bodies() {
    for wrong_id in [true, false] {
        let (mut client, mut peer, guard) = pair();
        let batch = batch();
        let server = async {
            let mut reply = receive_stage(&mut peer, &batch).await;
            if wrong_id {
                reply.request_id = CommandId::new();
            } else {
                let mut changed = batch.clone();
                changed.revision += 1;
                reply.result = Ok(ServerResult::SecretReview(Box::new(Reply::ReceiveNative {
                    batch: Box::new(changed),
                })));
            }
            framing::write_frame(peer.get_mut(), &reply).await.unwrap();
        };
        let (result, ()) = tokio::join!(
            client.stage_native(&batch, VALUES, || std::future::ready(true)),
            server
        );
        assert!(result.is_err());
        closed(&client, &mut peer, &guard).await;
    }
}

#[tokio::test]
async fn native_stage_checks_permission_after_the_echo_and_before_every_body() {
    for allowed in 0..VALUES.len() {
        let (mut client, mut peer, guard) = pair();
        let batch = batch();
        let mut checks = 0;
        let mut echoed = false;
        let marker = std::sync::atomic::AtomicBool::new(false);
        let server = async {
            let response = receive_stage(&mut peer, &batch).await;
            marker.store(true, std::sync::atomic::Ordering::SeqCst);
            framing::write_frame(peer.get_mut(), &response)
                .await
                .unwrap();
            let mut bytes = Vec::new();
            peer.read_to_end(&mut bytes).await.unwrap();
            assert_eq!(bytes, VALUES[..allowed].concat());
        };
        let permit = || {
            echoed = marker.load(std::sync::atomic::Ordering::SeqCst);
            checks += 1;
            std::future::ready(checks <= allowed)
        };
        let (result, ()) = tokio::join!(client.stage_native(&batch, VALUES, permit), server);
        assert!(result.is_err() && echoed);
        assert_eq!(checks, allowed + 1);
        closed(&client, &mut peer, &guard).await;
    }
}

#[tokio::test]
async fn native_stage_rejects_wrong_ack_and_discards_interrupted_stream() {
    let (mut client, mut peer, guard) = pair();
    let batch = batch();
    let server = async {
        receive_bodies(&mut peer, &batch).await;
        peer.get_mut().write_all(&[0]).await.unwrap();
    };
    let (result, ()) = tokio::join!(
        client.stage_native(&batch, VALUES, || std::future::ready(true)),
        server
    );
    assert!(result.is_err());
    closed(&client, &mut peer, &guard).await;

    let (mut client, mut peer, guard) = pair();
    tokio::select! {
        result = client.stage_native(&batch, VALUES, || std::future::ready(true)) => panic!("unexpected stage result {result:?}"),
        () = receive_bodies(&mut peer, &batch) => {}
    }
    closed(&client, &mut peer, &guard).await;
}

#[tokio::test]
async fn native_stage_consumes_even_an_empty_ack_and_submits_only_once() {
    let (mut client, mut peer, guard) = pair();
    let mut batch = batch();
    batch.entries.clear();
    let server = async {
        let reply = receive_stage(&mut peer, &batch).await;
        let mut bytes = framing::encode_frame(&reply).unwrap();
        bytes.push(1);
        peer.get_mut().write_all(&bytes).await.unwrap();
        let request_id = received(
            &mut peer,
            Exchange::SubmitNative {
                attachment: batch.attachment,
                batch: batch.batch,
                text: "continue".into(),
            },
        )
        .await;
        let receipt = CommandOutcome {
            command_id: batch.command,
            first_event: 4,
            last_event: 5,
            result: CommandResult::Run(Run {
                id: batch.run,
                session_id: batch.root,
                branch_id: batch.branch,
                epoch: 1,
                state: RunState::Running,
                reason: None,
                pause_requested: false,
                pause_reason: None,
                final_response: None,
                attempt_started_at: None,
                model_retry: None,
            }),
        };
        let reply = ServerResponse {
            version: PROTOCOL_VERSION,
            request_id,
            result: Ok(ServerResult::Command(Box::new(receipt))),
        };
        framing::write_frame(peer.get_mut(), &reply).await.unwrap();
    };
    let sender = async {
        client
            .stage_native(&batch, &[], || std::future::ready(true))
            .await
            .unwrap();
        client
            .submit_native(&batch, "continue".into())
            .await
            .unwrap();
    };
    tokio::join!(sender, server);
    assert_eq!(Arc::strong_count(&guard), 2);
    assert!(
        client
            .submit_native(&batch, "continue".into())
            .await
            .is_err()
    );
    closed(&client, &mut peer, &guard).await;
}

#[tokio::test]
async fn native_submit_consumes_the_stage_on_mismatch_and_on_cancellation() {
    for case in ["batch", "text", "cancel"] {
        let (mut client, mut peer, guard) = pair();
        let mut batch = batch();
        let server = async {
            receive_bodies(&mut peer, &batch).await;
            peer.get_mut().write_all(&[1]).await.unwrap();
        };
        let (result, ()) = tokio::join!(
            client.stage_native(&batch, VALUES, || std::future::ready(true)),
            server
        );
        result.unwrap();
        let mut text = batch
            .entries
            .iter()
            .map(|e| e.reference.label())
            .collect::<String>();
        match case {
            "batch" => batch.run = RunId::new(),
            "text" => text.insert(0, ' '),
            _ => {}
        }
        if case == "cancel" {
            let expected = Exchange::SubmitNative {
                attachment: batch.attachment,
                batch: batch.batch,
                text: text.clone(),
            };
            tokio::select! {
                _ = client.submit_native(&batch, text) => panic!("no turn receipt was sent"),
                _ = received(&mut peer, expected) => {}
            }
        } else {
            assert!(client.submit_native(&batch, text).await.is_err());
        }
        closed(&client, &mut peer, &guard).await;
    }
}

fn fresh_ask() -> secret_use::NativeAsk {
    let session = SessionId::new();
    secret_use::NativeAsk {
        attachment: CommandId::new(),
        actor: secret_use::Actor {
            session,
            root: session,
            parent: None,
            branch: BranchId::new(),
            assignment: 0,
            lease: RunLease {
                run_id: RunId::new(),
                epoch: 1,
            },
        },
        invocation: ToolInvocationId::new(),
        snapshot: CommandId::new(),
    }
}

async fn answer_frame(peer: &mut Peer, action: Exchange, reply: Reply) {
    let request_id = received(peer, action).await;
    let response = ServerResponse {
        version: PROTOCOL_VERSION,
        request_id,
        result: Ok(ServerResult::SecretReview(Box::new(reply))),
    };
    framing::write_frame(peer.get_mut(), &response)
        .await
        .unwrap();
}

#[tokio::test]
async fn secret_ask_inspection_accepts_only_matching_root_and_bounded_time() {
    let ask = fresh_ask();
    let wrong = fresh_ask();
    let mut replay = ask;
    replay.actor.lease.epoch += 1;
    for (returned, remaining_ms, valid) in [
        (Some(ask), 1, true),
        (Some(ask), secret_use::MAX_REVIEW_MS, true),
        (Some(ask), 0, false),
        (Some(ask), secret_use::MAX_REVIEW_MS + 1, false),
        (Some(wrong), 1, false),
        (Some(replay), 1, false),
        (None, 0, true),
        (None, 1, false),
    ] {
        let (mut client, mut peer, guard) = pair();
        let server = answer_frame(
            &mut peer,
            Exchange::InspectAsk {
                attachment: ask.attachment,
            },
            Reply::Asked {
                ask: returned,
                remaining_ms,
            },
        );
        let (result, ()) = tokio::join!(client.inspect_ask(ask.attachment), server);
        if valid {
            assert_eq!(result.unwrap(), returned.map(|a| (a, remaining_ms)));
        } else {
            assert!(result.is_err());
            closed(&client, &mut peer, &guard).await;
        }
    }
}

#[tokio::test]
async fn secret_ask_answer_requires_matching_echo_and_two_foreground_checks() {
    let ask = fresh_ask();
    let length = 4;
    for step in 0..=4 {
        let (mut client, mut peer, guard) = pair();
        let server = async {
            let mut echoed = ask;
            if step == 0 {
                echoed.snapshot = CommandId::new();
            }
            answer_frame(
                &mut peer,
                Exchange::AnswerAsk { ask, length },
                Reply::ReceiveAnswer {
                    ask: echoed,
                    length,
                },
            )
            .await;
            if step < 2 {
                return;
            }
            let mut raw = [0; 4];
            peer.read_exact(&mut raw).await.unwrap();
            assert_eq!(raw, b"one\n"[..]);
            peer.get_mut()
                .write_all(&[u8::from(step != 2)])
                .await
                .unwrap();
            if step == 4 {
                answer_frame(&mut peer, Exchange::CommitAsk { ask }, Reply::Recorded).await;
            }
        };
        let mut count = 0;
        let answer = client.answer_ask(ask, b"one\n", || {
            count += 1;
            std::future::ready(!matches!((count, step), (1, 1) | (2, 3)))
        });
        let (result, ()) = tokio::join!(answer, server);
        assert_eq!(count, [0, 1, 1, 2, 2][step]);
        if step == 4 {
            result.unwrap();
            assert!(!client.needs_reconnect());
        } else {
            assert!(result.is_err());
            closed(&client, &mut peer, &guard).await;
        }
    }
}

#[tokio::test]
async fn secret_ask_rejects_invalid_input_before_io_and_decline_never_sends_a_body() {
    let ask = fresh_ask();
    for value in [
        b"".as_slice(),
        b"x\0",
        b"\xff",
        &vec![b'x'; quip_secrets::active::MAX_BYTES + 1],
    ] {
        let (mut client, mut peer, guard) = pair();
        assert!(
            client
                .answer_ask(ask, value, || std::future::ready(true))
                .await
                .is_err()
        );
        closed(&client, &mut peer, &guard).await;
    }
    let (mut client, mut peer, _) = pair();
    let server = answer_frame(&mut peer, Exchange::DeclineAsk { ask }, Reply::Recorded);
    let (result, ()) = tokio::join!(client.decline_ask(ask), server);
    result.unwrap();
    drop(client);
    assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
}

fn fresh_use() -> secret_use::NativeUse {
    let root = fresh_ask();
    let child = secret_use::Actor {
        session: SessionId::new(),
        root: root.actor.root,
        parent: Some(root.actor.session),
        branch: BranchId::new(),
        assignment: 3,
        lease: RunLease {
            run_id: RunId::new(),
            epoch: 1,
        },
    };
    let key = Reference::new(CommandId::new(), NonZeroU64::MIN);
    secret_use::NativeUse {
        attachment: root.attachment,
        snapshot: root.snapshot,
        invocation: ToolInvocationId::new(),
        selection: secret_use::Selection {
            owner: root.actor,
            recipient: child,
        },
        operation: secret_use::Run {
            command: "consume".into(),
            stdin: format!("input: {}\n", key.label()),
        },
        borrowed: vec![key],
    }
}

#[tokio::test]
async fn secret_use_inspection_checks_the_attachment_assignment_and_remaining_time() {
    let review = fresh_use();
    let stale = {
        let mut stale = review.clone();
        stale.selection.owner.lease.epoch = 2;
        stale
    };
    let unrelated = {
        let mut unrelated = review.clone();
        unrelated.borrowed = fresh_use().borrowed;
        unrelated
    };
    for (returned, remaining_ms, valid) in [
        (Some(review.clone()), 1, true),
        (Some(review.clone()), secret_use::MAX_REVIEW_MS, true),
        (Some(review.clone()), 0, false),
        (Some(review.clone()), secret_use::MAX_REVIEW_MS + 1, false),
        (Some(fresh_use()), 1, false),
        (Some(stale), 1, false),
        (Some(unrelated), 1, false),
        (None, 1, false),
        (None, 0, true),
    ] {
        let (mut client, mut peer, guard) = pair();
        let server = answer_frame(
            &mut peer,
            Exchange::InspectUse {
                attachment: review.attachment,
            },
            Reply::UsePending {
                review: returned.clone().map(Box::new),
                remaining_ms,
            },
        );
        let (result, ()) = tokio::join!(client.inspect_use(review.attachment), server);
        if valid {
            assert_eq!(result.unwrap(), returned.map(|r| (r, remaining_ms)));
            assert!(!client.needs_reconnect());
        } else {
            assert!(result.is_err());
            closed(&client, &mut peer, &guard).await;
        }
    }
}

#[tokio::test]
async fn secret_use_decisions_echo_the_entire_offer_and_only_accept_a_receipt() {
    let review = fresh_use();
    for approve in [false, true] {
        for reply in [Reply::Recorded, Reply::Published] {
            let (mut client, mut peer, guard) = pair();
            let expected = if approve {
                Exchange::ApproveUse {
                    review: Box::new(review.clone()),
                }
            } else {
                Exchange::DeclineUse {
                    review: Box::new(review.clone()),
                }
            };
            let decision = async {
                if approve {
                    client.approve_use(&review).await
                } else {
                    client.decline_use(&review).await
                }
            };
            let accepted = reply == Reply::Recorded;
            let (result, ()) = tokio::join!(decision, answer_frame(&mut peer, expected, reply));
            assert_eq!(result.is_ok(), accepted);
            assert_eq!(client.needs_reconnect(), !accepted);
            drop(client);
            assert_eq!(Arc::strong_count(&guard), 1);
            assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
        }
    }
}

#[tokio::test]
async fn secret_use_invalid_or_interrupted_approval_retires_the_private_connection() {
    let (mut client, mut peer, guard) = pair();
    let mut invalid = fresh_use();
    invalid.operation.command = invalid.borrowed[0].label().into();
    assert!(client.approve_use(&invalid).await.is_err());
    closed(&client, &mut peer, &guard).await;

    let review = fresh_use();
    let expected = Exchange::ApproveUse {
        review: Box::new(review.clone()),
    };
    let (mut client, mut peer, guard) = pair();
    tokio::select! {
        _ = client.approve_use(&review) => panic!("no approval receipt was sent"),
        _ = received(&mut peer, expected.clone()) => {}
    }
    closed(&client, &mut peer, &guard).await;

    let (mut client, mut peer, guard) = pair();
    let server = async {
        let id = received(&mut peer, expected).await;
        let response = ServerResponse {
            version: PROTOCOL_VERSION,
            request_id: CommandId::new(),
            result: Ok(ServerResult::SecretReview(Box::new(Reply::Recorded))),
        };
        assert_ne!(id, response.request_id);
        framing::write_frame(peer.get_mut(), &response)
            .await
            .unwrap();
    };
    let (result, ()) = tokio::join!(client.approve_use(&review), server);
    assert!(result.is_err());
    closed(&client, &mut peer, &guard).await;
}
