use super::*;
use quip_secrets::active::ProtectedBytes;
use quip_types::secret_use::{ASK, NativeAsk};

#[tokio::test]
async fn ask_is_only_for_the_promoted_native_root() {
    let f = Fixture::new().await;
    let run = begin(&f).await;
    let mut client = Client::attach(&f, &run).await;
    let ordinary = register(&f, &run, &mut client);
    let generation = capture(&ordinary).await;
    assert!(!generation.accepts_ask());
    assert_eq!(
        generation
            .review(start(&f, &run, Call::Ask).await, Cancellation::new())
            .await,
        SecretResult::Withdrawn
    );

    let (f, _client, run, parent, _) = native::promoted().await;
    let generation = capture(&parent).await;
    assert!(generation.accepts_ask());
    let child = child(&f, &run).await;
    let worker = register_child(&f, &run, &child).await;
    let child_generation = capture(&worker).await;
    assert!(!child_generation.accepts_ask());
    assert_eq!(
        child_generation
            .review(start(&f, &child, Call::Ask).await, Cancellation::new())
            .await,
        SecretResult::Withdrawn
    );
    let _replacement = replace(&f, &run, &parent);
    assert!(!generation.accepts_ask());
}

async fn inspect(client: &mut Client) -> Option<(NativeAsk, u64)> {
    let Some(Reply::Asked { ask, remaining_ms }) = client
        .send(Exchange::InspectAsk {
            attachment: client.attachment,
        })
        .await
    else {
        panic!("expected a native entry inspection")
    };
    if let Some(ask) = ask {
        assert!((1..=MAX_REVIEW_MS).contains(&remaining_ms));
        Some((ask, remaining_ms))
    } else {
        assert_eq!(remaining_ms, 0);
        None
    }
}

async fn present_ask(
    f: &Fixture,
    client: &mut Client,
    run: &Run,
    registration: &Registration,
    stop: Cancellation,
) -> (NativeAsk, JoinHandle<SecretResult>, pending::Proposal) {
    let g = capture(registration).await;
    let actor = g.scope.actor();
    let proposal = start(f, run, Call::Ask).await;
    let replay = pending::Proposal {
        invocation: proposal.invocation,
        call_id: proposal.call_id.clone(),
        node: proposal.node,
        call: Call::Ask,
    };
    let task = tokio::spawn(g.review(proposal, stop));
    let (ask, ms) = timeout(Duration::from_secs(3), async {
        loop {
            if let Some(ask) = inspect(client).await {
                return ask;
            }
            assert!(!task.is_finished(), "premature refusal");
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(ask.attachment, client.attachment);
    assert_eq!(ask.actor, actor);
    assert_eq!(ask.invocation, replay.invocation);
    assert!(
        inspect(client)
            .await
            .is_some_and(|(current, left)| current == ask && left <= ms)
    );
    (ask, task, replay)
}

fn body() -> ProtectedBytes {
    ProtectedBytes::new(b"fresh".to_vec())
}

async fn stage_body(client: &mut Client, ask: NativeAsk) {
    assert_eq!(
        client.send(Exchange::AnswerAsk { ask, length: 5 }).await,
        Some(Reply::ReceiveAnswer { ask, length: 5 })
    );
    client.connection.stage_answer(ask, body()).await.unwrap();
}

#[tokio::test]
async fn ask_grants_a_new_label_only_on_exact_commit_and_cannot_replay() {
    let (f, mut client, run, parent, _) = native::promoted().await;
    let filter = f.supervisor.coordination.active_filter(run.session_id);
    assert!(inspect(&mut client).await.is_none());
    let (ask, task, replay) =
        present_ask(&f, &mut client, &run, &parent, Cancellation::new()).await;
    assert!(client.poll().await.is_none());
    assert!(client.claim(ask.snapshot, CommandId::new()).await.is_none());
    assert!(client.connection.stage_answer(ask, body()).await.is_none());
    assert!(client.send(Exchange::CommitAsk { ask }).await.is_none());

    for field in ["attachment", "actor", "invocation", "snapshot"] {
        let mut wrong = ask;
        match field {
            "attachment" => wrong.attachment = CommandId::new(),
            "actor" => wrong.actor.lease.run_id = RunId::new(),
            "invocation" => wrong.invocation = ToolInvocationId::new(),
            _ => wrong.snapshot = CommandId::new(),
        }
        assert_eq!(
            client
                .send(Exchange::AnswerAsk {
                    ask: wrong,
                    length: 5
                })
                .await,
            None
        );
        assert_eq!(client.send(Exchange::DeclineAsk { ask: wrong }).await, None);
    }
    for length in [0, quip_secrets::active::MAX_BYTES as u32 + 1] {
        assert_eq!(client.send(Exchange::AnswerAsk { ask, length }).await, None);
    }
    stage_body(&mut client, ask).await;
    assert_eq!(
        client.send(Exchange::AnswerAsk { ask, length: 5 }).await,
        None
    );
    assert!(client.connection.stage_answer(ask, body()).await.is_none());
    let stale = NativeAsk {
        snapshot: CommandId::new(),
        ..ask
    };
    assert_eq!(client.send(Exchange::CommitAsk { ask: stale }).await, None);
    assert!(!task.is_finished());
    assert_eq!(filter.redact("fresh"), "fresh");
    assert_eq!(
        client.send(Exchange::CommitAsk { ask }).await,
        Some(Reply::Recorded)
    );
    let SecretResult::Entered(id) = result(task).await else {
        panic!("missing label")
    };
    let key = Reference::new(id, std::num::NonZeroU64::MIN);
    assert_ne!(filter.redact("fresh"), "fresh");
    assert!(inspect(&mut client).await.is_none());
    assert_eq!(client.send(Exchange::CommitAsk { ask }).await, None);
    {
        let mut state = client.mail.0.reviews.lock().unwrap();
        let terminal = state.terminal(parent.0.work.owner.unwrap()).unwrap();
        let markers = Reference::occurrences(key.label()).unwrap();
        let input = terminal.vault.expand(key.label(), &markers).unwrap();
        assert!(input.as_bytes() == b"fresh");
        assert!(terminal.clear_native(direct::Creator::from(parent.0.work.as_ref()), &key));
    }
    assert_eq!(filter.redact("fresh"), "fresh");
    assert_eq!(
        timeout(
            Duration::from_secs(3),
            capture(&parent).await.review(replay, Cancellation::new())
        )
        .await
        .unwrap(),
        SecretResult::Withdrawn
    );
}

#[tokio::test]
async fn ask_overlap_and_github_approval_cannot_displace_a_prompt() {
    let (f, mut client, run, parent, _) = native::promoted().await;
    let (ask, task, replay) =
        present_ask(&f, &mut client, &run, &parent, Cancellation::new()).await;
    assert_eq!(
        timeout(
            Duration::from_secs(3),
            capture(&parent).await.review(replay, Cancellation::new())
        )
        .await
        .unwrap(),
        SecretResult::Busy
    );
    let decline = Exchange::Decline {
        attachment: ask.attachment,
        snapshot: ask.snapshot,
        reason: quip_types::secret_use::NonUse::Declined,
    };
    assert!(client.send(decline).await.is_none());
    assert_eq!(
        client.send(Exchange::DeclineAsk { ask }).await,
        Some(Reply::Recorded)
    );
    assert_eq!(result(task).await, SecretResult::Declined);
    assert_eq!(client.send(Exchange::DeclineAsk { ask }).await, None);
    assert!(inspect(&mut client).await.is_none());
}

#[tokio::test]
async fn ask_rejects_malformed_bodies_without_a_grant() {
    for bytes in [b"bad".as_slice(), b"bad\0x", &[255; 5]] {
        let (f, mut client, run, parent, _) = native::promoted().await;
        let (ask, task, _) = present_ask(&f, &mut client, &run, &parent, Cancellation::new()).await;
        assert_eq!(
            client.send(Exchange::AnswerAsk { ask, length: 5 }).await,
            Some(Reply::ReceiveAnswer { ask, length: 5 })
        );
        assert!(
            client
                .connection
                .stage_answer(ask, ProtectedBytes::new(bytes.to_vec()))
                .await
                .is_none()
        );
        assert!(client.connection.stage_answer(ask, body()).await.is_none());
        assert_eq!(client.send(Exchange::CommitAsk { ask }).await, None);
        assert_eq!(result(task).await, SecretResult::Withdrawn);
    }
}

#[tokio::test]
async fn ask_loses_a_staged_answer_on_revocation_or_disconnect() {
    for change in [
        "primary",
        "attachment",
        "cancel",
        "policy",
        "pause",
        "replacement",
        "abort",
    ] {
        let (f, mut client, run, parent, _) = native::promoted().await;
        let filter = f.supervisor.coordination.active_filter(run.session_id);
        let stop = Cancellation::new();
        let (ask, task, _) = present_ask(&f, &mut client, &run, &parent, stop.clone()).await;
        stage_body(&mut client, ask).await;
        match change {
            "primary" => client.primary.reset(),
            "attachment" => client.connection.reset(),
            "cancel" => stop.cancel(),
            "policy" => {
                f.command(Command::SetChatTools {
                    session_id: run.session_id,
                    expected_revision: 0,
                    flags: ToolFlags {
                        exclude: vec![ASK.into()],
                        ..Default::default()
                    },
                })
                .await;
                assert!(!capture(&parent).await.accepts_ask());
                f.command(Command::SetChatTools {
                    session_id: run.session_id,
                    expected_revision: 1,
                    flags: ToolFlags::default(),
                })
                .await;
            }
            "pause" => {
                f.command(Command::RequestRunPause { lease: run.lease() })
                    .await;
            }
            "replacement" => drop(replace(&f, &run, &parent)),
            "abort" => {
                task.abort();
                assert!(task.await.unwrap_err().is_cancelled());
                assert!(client.send(Exchange::CommitAsk { ask }).await.is_none());
                assert_eq!(filter.redact("fresh"), "fresh");
                continue;
            }
            _ => unreachable!(),
        }
        assert!(
            client.send(Exchange::CommitAsk { ask }).await.is_none(),
            "{change}"
        );
        assert_eq!(result(task).await, SecretResult::Withdrawn);
        assert_eq!(filter.redact("fresh"), "fresh");
    }
}
