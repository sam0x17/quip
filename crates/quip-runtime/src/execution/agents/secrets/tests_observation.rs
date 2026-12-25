use super::*;
use quip_types::secret_use::{Selection, Wait, WaitStage};

pub(super) async fn observing(f: &Fixture, root: SessionId, task: &JoinHandle<SecretResult>) {
    timeout(Duration::from_secs(3), async {
        loop {
            let subscribed = f.supervisor.coordination.reviews.lock().unwrap().terminals[&root]
                .changed
                .receiver_count()
                > 0;
            assert!(!task.is_finished(), "observer returned before the handoff");
            if subscribed {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // Barrier behind the read that installed the subscription.
    f.journal.call(|_| Ok(())).await.unwrap();
    assert!(!task.is_finished());
}

pub(super) fn wait(reference: &Reference, peer: SessionId, stage: WaitStage) -> Call {
    Call::Wait(Wait {
        reference: reference.clone(),
        peer,
        stage,
    })
}

#[tokio::test]
async fn sender_waits_for_publication_without_opening_a_review() {
    for outcome in [
        "published",
        "cancelled",
        "detached",
        "wrong-way",
        "gone",
        "stale",
    ] {
        let f = Fixture::new().await;
        let root = begin(&f).await;
        let mut client = Client::attach(&f, &root).await;
        let sender = register(&f, &root, &mut client);
        let child = child(&f, &root).await;
        let worker = register_child(&f, &root, &child).await;
        let generation = capture(&sender).await;
        let mut selection = Selection {
            owner: generation.scope.actor(),
            recipient: capture(&worker).await.scope.actor(),
        };
        let reference = Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
        let call = wait(&reference, child.session_id, WaitStage::Selection);
        let mut proposal = start(&f, &root, call).await;
        if outcome == "stale" {
            proposal.node = NodeId::new();
            assert_eq!(
                generation.observe(proposal, Cancellation::new()).await,
                SecretResult::Withdrawn
            );
            continue;
        }
        let cancellation = Cancellation::new();
        let task = tokio::spawn(generation.observe(proposal, cancellation.clone()));
        observing(&f, root.session_id, &task).await;
        assert!(client.health().await == (None, Vec::new()));
        match outcome {
            "cancelled" => cancellation.cancel(),
            "gone" => drop(worker),
            "detached" => client.connection.reset(),
            _ => {
                if outcome == "wrong-way" {
                    std::mem::swap(&mut selection.owner, &mut selection.recipient);
                }
                let message = Exchange::Publish {
                    attachment: client.attachment,
                    selection: Box::new(selection),
                    references: vec![reference],
                };
                assert_eq!(client.send(message).await, Some(Reply::Published));
                assert_eq!(client.retained().await.len(), 1);
            }
        }
        assert_eq!(
            result(task).await,
            if outcome == "published" {
                SecretResult::Ready(WaitStage::Selection)
            } else {
                SecretResult::Withdrawn
            }
        );
    }
}

#[tokio::test]
async fn unbound_peers_cannot_wait_for_a_review_or_probe_a_spent_reference() {
    for stage in [WaitStage::Selection, WaitStage::Offer, WaitStage::Released] {
        let f = Fixture::new().await;
        let root = begin(&f).await;
        let mut client = Client::attach(&f, &root).await;
        let sender = register(&f, &root, &mut client);
        let generation = capture(&sender).await;
        let reference = Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
        let call = wait(&reference, SessionId::new(), stage);
        let proposal = start(&f, &root, call).await;
        let task = tokio::spawn(generation.observe(proposal, Cancellation::new()));
        assert_eq!(result(task).await, SecretResult::Withdrawn);
        assert!(client.retained().await.is_empty());
    }
}

async fn settle(f: &Fixture, run: &Run, id: ToolInvocationId) {
    f.command(Command::SettleTool {
        lease: run.lease(),
        id,
        outcome: ToolOutcome {
            content: vec![ContentBlock::text("Observed.")],
            is_error: false,
            structured_content: serde_json::Value::Null,
        },
    })
    .await;
}

#[tokio::test]
async fn a_parent_ready_to_redeem_first_cannot_strand_its_sender() {
    let f = Fixture::new().await;
    let root = begin(&f).await;
    let mut client = Client::attach(&f, &root).await;
    let parent = register(&f, &root, &mut client);
    let child = child(&f, &root).await;
    let worker = register_child(&f, &root, &child).await;
    let reference = Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
    let selection = Selection {
        owner: capture(&worker).await.scope.actor(),
        recipient: capture(&parent).await.scope.actor(),
    };
    assert_eq!(
        client
            .send(Exchange::Publish {
                attachment: client.attachment,
                selection: Box::new(selection),
                references: vec![reference.clone()]
            })
            .await,
        Some(Reply::Published)
    );
    let call = Call::Share(Share {
        recipient: root.session_id,
        reference: reference.clone(),
        action: action(),
    });
    let (review, share) = present(
        &mut client,
        capture(&worker).await,
        start(&f, &child, call).await,
    )
    .await;
    let correlation = CommandId::new();
    client.claim(review.snapshot, correlation).await.unwrap();
    client
        .finish(review.snapshot, correlation, Status::Offered)
        .await
        .unwrap();
    assert_eq!(result(share).await, SecretResult::Claimed(Status::Offered));
    settle(&f, &child, review.invocation).await;

    // The recipient gets its next inference before the sender does.
    let recipient = capture(&parent).await;
    let proposal = start(
        &f,
        &root,
        wait(&reference, child.session_id, WaitStage::Offer),
    )
    .await;
    let invocation = proposal.invocation;
    let ready = tokio::spawn(recipient.observe(proposal, Cancellation::new()));
    observing(&f, root.session_id, &ready).await;
    let sender = capture(&worker).await;
    let proposal = start(
        &f,
        &child,
        wait(&reference, root.session_id, WaitStage::Released),
    )
    .await;
    let closed = tokio::spawn(sender.observe(proposal, Cancellation::new()));
    assert_eq!(result(ready).await, SecretResult::Ready(WaitStage::Offer));
    settle(&f, &root, invocation).await;

    let (review, use_task) = present(
        &mut client,
        capture(&parent).await,
        start(&f, &root, request(Some(reference))).await,
    )
    .await;
    let correlation = CommandId::new();
    client.claim(review.snapshot, correlation).await.unwrap();
    assert!(!closed.is_finished());
    client
        .finish(review.snapshot, correlation, Status::Passed)
        .await
        .unwrap();
    assert_eq!(
        result(use_task).await,
        SecretResult::Claimed(Status::Passed)
    );
    drop(parent);
    assert_eq!(
        result(closed).await,
        SecretResult::Ready(WaitStage::Released)
    );
}

#[tokio::test]
async fn an_outdated_unregistered_child_does_not_hold_the_sender_open() {
    let f = Fixture::new().await;
    let root = begin(&f).await;
    let mut client = Client::attach(&f, &root).await;
    let parent = register(&f, &root, &mut client);
    let child = child(&f, &root).await;
    let mut record = started_child(&f, &child).await;
    record.assignment_event += 1;
    f.supervisor
        .coordination
        .secret_spawner(AgentActor::Session {
            id: root.session_id,
            lease: root.lease(),
        })
        .unwrap()
        .record(&record);
    let generation = capture(&parent).await;
    let reference = Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
    let proposal = start(
        &f,
        &root,
        wait(&reference, child.session_id, WaitStage::Selection),
    )
    .await;
    let task = tokio::spawn(generation.observe(proposal, Cancellation::new()));
    assert_eq!(result(task).await, SecretResult::Withdrawn);
    assert!(client.retained().await.is_empty());
}
