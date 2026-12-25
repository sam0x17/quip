use super::*;
use direct::input::Input;
use exchange::native::family::use_once::Permit;
use quip_types::secret_use::{NativeUse, Run as CommandRun};

type Waiting = JoinHandle<std::result::Result<Option<Permit>, SecretResult>>;

fn own(work: &Registration) -> Reference {
    let key = Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
    let mut state = work.0.coordination.reviews.lock().unwrap();
    let terminal = state.terminal(work.0.work.owner.unwrap()).unwrap();
    assert!(terminal.native.remember(&key));
    terminal
        .vault
        .insert_bytes(key.clone(), b"child-value")
        .unwrap();
    terminal.grants.insert(
        key.label().to_owned(),
        direct::Creator::from(work.0.work.as_ref()),
    );
    key
}

async fn inspect(client: &mut Client) -> Option<NativeUse> {
    let Some(Reply::UsePending {
        review,
        remaining_ms,
    }) = client
        .send(Exchange::InspectUse {
            attachment: client.attachment,
        })
        .await
    else {
        panic!("expected command review response")
    };
    if let Some(review) = review {
        assert!((1..=MAX_REVIEW_MS).contains(&remaining_ms));
        Some(*review)
    } else {
        assert_eq!(remaining_ms, 0);
        None
    }
}

async fn request(
    f: &Fixture,
    client: &mut Client,
    run: &Run,
    recipient: &Registration,
    template: String,
    stop: Cancellation,
) -> (NativeUse, Waiting, pending::Proposal) {
    let g = capture(recipient).await;
    let actor = g.scope.actor();
    let operation = CommandRun {
        command: "cat".to_owned(),
        stdin: template,
    };
    let proposal = start(f, run, Call::Run(operation.clone())).await;
    let replay = pending::Proposal {
        invocation: proposal.invocation,
        call_id: proposal.call_id.clone(),
        node: proposal.node,
        call: proposal.call.clone(),
    };
    let task = tokio::spawn(async move { g.review_use(proposal, stop).await });
    let review = timeout(Duration::from_secs(3), async {
        loop {
            if let Some(review) = inspect(client).await {
                return review;
            }
            assert!(!task.is_finished(), "premature refusal");
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(review.valid());
    assert_eq!(review.selection.recipient, actor);
    assert_eq!(review.attachment, client.attachment);
    assert_eq!(review.invocation, replay.invocation);
    assert_eq!(review.operation, operation);
    assert_eq!(inspect(client).await.as_ref(), Some(&review));
    (review, task, replay)
}

async fn approve(client: &mut Client, review: &NativeUse, task: Waiting) -> Permit {
    let message = || Exchange::ApproveUse {
        review: Box::new(review.clone()),
    };
    assert_eq!(client.send(message()).await, Some(Reply::Recorded));
    assert!(client.send(message()).await.is_none());
    assert!(inspect(client).await.is_none());
    timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn single_use_binds_exact_call_and_each_label_in_either_direction() {
    for reverse in [false, true] {
        let (f, mut client, run, parent, root_key) = native::promoted().await;
        let child = child(&f, &run).await;
        let worker = register_child(&f, &run, &child).await;
        let child_key = own(&worker);
        let (sender, recipient, active, borrowed, local, expected) = if reverse {
            (
                &worker,
                &parent,
                &run,
                child_key,
                root_key,
                "child-value first child-value",
            )
        } else {
            (
                &parent,
                &worker,
                &child,
                root_key,
                child_key,
                "first child-value first",
            )
        };
        let template = format!(
            "{} {} {}",
            borrowed.label(),
            local.label(),
            borrowed.label()
        );
        let (review, task, replay) = request(
            &f,
            &mut client,
            active,
            recipient,
            template,
            Cancellation::new(),
        )
        .await;
        assert_eq!(review.selection.owner, capture(sender).await.scope.actor());
        assert_eq!(review.borrowed, [borrowed]);
        for field in 0..8 {
            let mut bad = review.clone();
            match field {
                0 => bad.snapshot = CommandId::new(),
                1 => bad.attachment = CommandId::new(),
                2 => bad.invocation = ToolInvocationId::new(),
                3 => bad.operation.command = "true".into(),
                4 => bad.operation.stdin.push('!'),
                5 => bad.selection.owner.lease.run_id = RunId::new(),
                6 => bad.selection.recipient.lease.run_id = RunId::new(),
                _ => bad.borrowed = vec![local.clone()],
            }
            assert!(
                client
                    .send(Exchange::ApproveUse {
                        review: Box::new(bad.clone())
                    })
                    .await
                    .is_none()
            );
            assert!(
                client
                    .send(Exchange::DeclineUse {
                        review: Box::new(bad)
                    })
                    .await
                    .is_none()
            );
        }
        let permit = approve(&mut client, &review, task).await;
        let g = capture(recipient).await;
        let permit = f
            .journal
            .call(move |store| {
                let id = review.invocation;
                let op = review.operation;
                assert!(Input::for_operation(&g, store, id, &op, None).is_none());
                assert!(
                    Input::for_operation(&g, store, ToolInvocationId::new(), &op, Some(&permit))
                        .is_none()
                );
                let mut other = op.clone();
                other.command.push_str(" -n");
                assert!(Input::for_operation(&g, store, id, &other, Some(&permit)).is_none());
                let (access, bytes) =
                    Input::for_operation(&g, store, id, &op, Some(&permit)).unwrap();
                assert!(bytes.as_bytes() == expected.as_bytes());
                assert!(Input::for_operation(&g, store, id, &op, Some(&permit)).is_none());
                assert_eq!(
                    access.recheck(&g, store, &op.stdin),
                    Some(SecretResult::Executed)
                );
                Ok(permit)
            })
            .await
            .unwrap();
        drop(permit);
        assert!(matches!(
            capture(recipient)
                .await
                .review_use(replay, Cancellation::new())
                .await,
            Err(SecretResult::Withdrawn)
        ));
        assert!(inspect(&mut client).await.is_none());
    }
}

#[tokio::test]
async fn single_use_stops_on_denial_either_assignment_loss_disconnect_or_clear() {
    for case in [
        "decline",
        "cancel",
        "parent",
        "child",
        "primary",
        "connection",
        "owned",
        "borrowed",
        "aborted",
    ] {
        let (f, mut client, run, parent, key) = native::promoted().await;
        let child = child(&f, &run).await;
        let worker = register_child(&f, &run, &child).await;
        let own_key = own(&worker);
        let stop = Cancellation::new();
        let template = format!("{} {}", key.label(), own_key.label());
        let (review, task, replay) =
            request(&f, &mut client, &child, &worker, template, stop.clone()).await;
        let g = capture(&worker).await;
        match case {
            "decline" => assert_eq!(
                client
                    .send(Exchange::DeclineUse {
                        review: Box::new(review.clone())
                    })
                    .await,
                Some(Reply::Recorded)
            ),
            "cancel" => stop.cancel(),
            "parent" => drop(parent),
            "child" => drop(worker),
            "primary" => client.primary = SecretConnection::default(),
            "connection" => client.connection = SecretConnection::default(),
            "aborted" => task.abort(),
            _ => {
                let (owner, label) = if case == "owned" {
                    (&worker, &own_key)
                } else {
                    (&parent, &key)
                };
                let mut state = owner.0.coordination.reviews.lock().unwrap();
                assert!(
                    state
                        .terminal(g.owner)
                        .unwrap()
                        .clear_native(direct::Creator::from(owner.0.work.as_ref()), label)
                );
            }
        }
        let outcome = timeout(Duration::from_secs(3), task).await.unwrap();
        match case {
            "aborted" => assert!(outcome.is_err()),
            "decline" => assert!(matches!(outcome.unwrap(), Err(SecretResult::Declined))),
            _ => assert!(
                matches!(outcome.unwrap(), Err(SecretResult::Withdrawn)),
                "{case}"
            ),
        }
        assert!(
            client
                .send(Exchange::ApproveUse {
                    review: Box::new(review)
                })
                .await
                .is_none()
        );
        assert!(matches!(
            g.review_use(replay, Cancellation::new()).await,
            Err(SecretResult::Withdrawn)
        ));
    }
}

#[tokio::test]
async fn single_use_prior_registration_or_cancelled_permit_cannot_admit() {
    for case in ["cancel", "parent", "child", "clear"] {
        let (f, mut client, run, parent, key) = native::promoted().await;
        let child = child(&f, &run).await;
        let worker = register_child(&f, &run, &child).await;
        let stop = Cancellation::new();
        let (review, task, _) = request(
            &f,
            &mut client,
            &child,
            &worker,
            key.label().to_owned(),
            stop.clone(),
        )
        .await;
        let permit = approve(&mut client, &review, task).await;
        let g = capture(&worker).await;
        let _replacement = match case {
            "parent" => Some(replace(&f, &run, &parent)),
            "child" => Some(register_child(&f, &run, &child).await),
            "clear" => {
                let mut state = parent.0.coordination.reviews.lock().unwrap();
                assert!(
                    state
                        .terminal(g.owner)
                        .unwrap()
                        .clear_native(direct::Creator::from(parent.0.work.as_ref()), &key)
                );
                None
            }
            _ => {
                stop.cancel();
                None
            }
        };
        f.journal
            .call(move |store| {
                assert!(
                    Input::for_operation(
                        &g,
                        store,
                        review.invocation,
                        &review.operation,
                        Some(&permit)
                    )
                    .is_none()
                );
                Ok(())
            })
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn single_use_creator_needs_no_review_and_foreign_unregistered_label_is_refused() {
    for valid in [true, false] {
        let (f, mut client, run, parent, mut key) = native::promoted().await;
        if !valid {
            key = Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
        }
        let op = CommandRun {
            command: "cat".into(),
            stdin: key.label().to_owned(),
        };
        let proposal = start(&f, &run, Call::Run(op)).await;
        let result = capture(&parent)
            .await
            .review_use(proposal, Cancellation::new())
            .await;
        if valid {
            assert!(matches!(result, Ok(None)));
        } else {
            assert!(matches!(result, Err(SecretResult::Withdrawn)));
        }
        assert!(inspect(&mut client).await.is_none());
    }
}

use quip_types::secret_use::Handoff;
fn send(peer: SessionId, key: &Reference) -> Call {
    Call::Handoff(Handoff::Send {
        peer,
        reference: key.clone(),
    })
}

fn receive(peer: SessionId) -> Call {
    Call::Handoff(Handoff::Receive { peer })
}

async fn waiting(
    f: &Fixture,
    run: &Run,
    work: &Registration,
    call: Call,
    stop: Cancellation,
) -> JoinHandle<SecretResult> {
    let proposal = start(f, run, call).await;
    let generation = capture(work).await;
    tokio::spawn(generation.handoff(proposal, stop))
}

#[tokio::test]
async fn native_handoff_holds_sender_until_the_exact_command_settles_in_either_direction() {
    for reverse in [false, true] {
        let (f, mut client, run, parent, root_key) = native::promoted().await;
        let child = child(&f, &run).await;
        let worker = register_child(&f, &run, &child).await;
        let (from, to, source, recipient, key) = if reverse {
            (&child, &run, &worker, &parent, own(&worker))
        } else {
            (&run, &child, &parent, &worker, root_key)
        };
        let proposal = start(&f, to, receive(from.session_id)).await;
        let id = proposal.invocation;
        let generation = capture(recipient).await;
        let receiver = tokio::spawn(generation.handoff(proposal, Cancellation::new()));
        observation::observing(&f, run.session_id, &receiver).await;
        let sender = waiting(
            &f,
            from,
            source,
            send(to.session_id, &key),
            Cancellation::new(),
        )
        .await;
        let (namespace, generation) = key.parts().unwrap();
        assert_eq!(
            result(receiver).await,
            SecretResult::Received(namespace, generation)
        );
        assert!(inspect(&mut client).await.is_none());
        assert!(!sender.is_finished());
        f.command(Command::SettleTool {
            lease: to.lease(),
            id,
            outcome: ToolOutcome {
                content: vec![ContentBlock::text(key.label())],
                is_error: false,
                structured_content: serde_json::Value::Null,
            },
        })
        .await;
        let (review, task, _) = request(
            &f,
            &mut client,
            to,
            recipient,
            key.label().to_owned(),
            Cancellation::new(),
        )
        .await;
        assert!(!sender.is_finished());
        if reverse {
            assert_eq!(
                client
                    .send(Exchange::DeclineUse {
                        review: Box::new(review)
                    })
                    .await,
                Some(Reply::Recorded)
            );
            assert!(matches!(task.await.unwrap(), Err(SecretResult::Declined)));
        } else {
            let permit = approve(&mut client, &review, task).await;
            assert!(!sender.is_finished());
            drop(permit);
        }
        assert_eq!(result(sender).await, SecretResult::HandedBack);
        assert!(inspect(&mut client).await.is_none());
    }
}

#[tokio::test]
async fn native_handoff_rejects_cancelled_or_replaced_peers_and_wrong_ownership() {
    for case in [
        "sender", "receiver", "work", "wrong", "replaced", "cleared", "stale", "aborted",
    ] {
        let (f, mut client, run, parent, key) = native::promoted().await;
        let child = child(&f, &run).await;
        let worker = register_child(&f, &run, &child).await;
        let stop = Cancellation::new();
        let call = match case {
            "receiver" => receive(child.session_id),
            "wrong" => send(child.session_id, &own(&worker)),
            _ => send(child.session_id, &key),
        };
        let g = capture(&parent).await;
        let mut proposal = start(&f, &run, call).await;
        if case == "stale" {
            proposal.node = NodeId::new();
        }
        let task = tokio::spawn(g.handoff(proposal, stop.clone()));
        if !matches!(case, "wrong" | "stale") {
            observation::observing(&f, run.session_id, &task).await;
        }
        let mut replacement = None;
        match case {
            "sender" | "receiver" => stop.cancel(),
            "work" => drop(worker),
            "replaced" => replacement = Some(register_child(&f, &run, &child).await),
            "cleared" => {
                let mut state = parent.0.coordination.reviews.lock().unwrap();
                assert!(
                    state
                        .terminal(parent.0.work.owner.unwrap())
                        .unwrap()
                        .clear_native(direct::Creator::from(parent.0.work.as_ref()), &key)
                );
            }
            "aborted" => task.abort(),
            _ => (),
        }
        if case == "aborted" {
            assert!(task.await.unwrap_err().is_cancelled());
        } else {
            assert_eq!(result(task).await, SecretResult::Withdrawn, "{case}");
        }
        assert!(inspect(&mut client).await.is_none());
        assert!(
            parent
                .0
                .coordination
                .reviews
                .lock()
                .unwrap()
                .terminal(parent.0.work.owner.unwrap())
                .unwrap()
                .native
                .sending
                .is_none()
        );
        drop(replacement);
    }
}

#[tokio::test]
async fn native_handoff_follows_the_exact_spawn_through_registration() {
    let (f, _client, run, parent, key) = native::promoted().await;
    let child = child(&f, &run).await;
    let record = started_child(&f, &child).await;
    let c = &f.supervisor.coordination;
    c.secret_spawner(AgentActor::Session {
        id: run.session_id,
        lease: run.lease(),
    })
    .unwrap()
    .record(&record);
    let stop = Cancellation::new();
    let sender = waiting(
        &f,
        &run,
        &parent,
        send(child.session_id, &key),
        stop.clone(),
    )
    .await;
    observation::observing(&f, run.session_id, &sender).await;
    let worker = c.register_work(&child, Some(&record), None, &Cancellation::new());
    let receiver = waiting(
        &f,
        &child,
        &worker,
        receive(run.session_id),
        Cancellation::new(),
    )
    .await;
    let (id, n) = key.parts().unwrap();
    assert_eq!(result(receiver).await, SecretResult::Received(id, n));
    assert!(!sender.is_finished());
    stop.cancel();
    assert_eq!(result(sender).await, SecretResult::Withdrawn);
}

#[tokio::test]
async fn native_handoff_retires_child_access_before_the_parent_finishes_filtering() {
    let (f, _client, run, parent, root_key) = native::promoted().await;
    let child = child(&f, &run).await;
    let worker = register_child(&f, &run, &child).await;
    let key = own(&worker);
    let c = &f.supervisor.coordination;
    let filter = c.active_filter(run.session_id);
    let owner = parent.0.work.owner.unwrap();
    let (before, count) = filter.revision().unwrap();
    drop(worker);
    {
        let mut state = c.reviews.lock().unwrap();
        let terminal = state.terminal(owner).unwrap();
        assert!(!terminal.grants.contains_key(key.label()));
        assert!(
            terminal
                .vault
                .expand(key.label(), &Reference::occurrences(key.label()).unwrap())
                .is_err()
        );
        assert!(terminal.grants.contains_key(root_key.label()));
    }
    assert_eq!(filter.revision(), Some((before, count)));
    assert_ne!(filter.redact("child-value"), "child-value");
    drop(parent);
    assert_eq!(filter.revision(), Some((before + 1, count - 1)));
    assert_eq!(filter.redact("child-value"), "child-value");
    assert_ne!(filter.redact("first"), "first");
}
