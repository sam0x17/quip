//! One inference slot. Answer each provider step immediately so neither
//! actor can keep an assignment alive by holding a model request open.
use super::*;
use quip_types::secret_use::WAIT;

const CLOSED: &str = "Handoff closed. This does not confirm command success.";

struct Delivery {
    sent: Value,
    receive: Value,
    label: Reference,
    captured: String,
    parent: SessionId,
    child: SessionId,
}

// Parse peer IDs from what each model actually saw. The assignment
// never contains a label. Either side can reach secret_wait first.
async fn start(listener: &TcpListener, first: Step, down: bool) -> Delivery {
    let objective = if down {
        "Receive my test value and use it once."
    } else {
        "Create a test value and send it to me."
    };
    let assignment = json!({"objective":objective,"workspace":"worktree"});
    first
        .tool("assign", "agent_spawn", assignment.clone())
        .await;
    let capture = generated::editor_capture();
    let mut generating = false;
    let mut parent = None;
    let mut child = None;
    let mut sent = None;
    let mut receive = None;
    let mut initial = None;
    // Exactly one capture and one public wait from each participant.
    for _ in 0..3 {
        let step = Step::next(listener).await;
        let peer = if step.child {
            *parent.get_or_insert_with(|| {
                let (id, task) = serial::delegation(&step);
                assert_eq!(task, objective);
                id
            })
        } else {
            *child.get_or_insert_with(|| serial::assigned(&step, &assignment))
        };
        if step.child == down {
            assert!(receive.is_none(), "receiver woke before the handoff");
            let args = json!({"peer":peer,"stage":"receive"});
            initial = Some(step.request["messages"].to_string());
            step.tool("receive", WAIT, args.clone()).await;
            receive = Some(args);
        } else if !generating {
            generating = true;
            step.tool("create", CAPTURE, capture.clone()).await;
        } else {
            assert!(sent.is_none(), "sender woke before the command");
            let (id, text) = step.receipt(CAPTURE, &capture);
            let label = Step::public_label(text);
            let args = json!({"peer":peer,"stage":"send","reference":label});
            sent = Some((args.clone(), label, id.to_owned()));
            step.tool("send", WAIT, args).await;
        }
    }
    let (sent, label, captured) = sent.expect("missing sender");
    assert!(!initial.unwrap().contains(label.label()));
    Delivery {
        sent,
        receive: receive.unwrap(),
        label,
        captured,
        parent: parent.unwrap(),
        child: child.unwrap(),
    }
}

async fn sender_wait(client: &mut Client, actor: Actor, args: &Value) -> String {
    let run_id = actor.lease.run_id;
    let ServerResult::Tools(rows) = client
        .request(ClientAction::ListRunTools {
            run_id,
            after: None,
            limit: 16,
        })
        .await
        .unwrap()
    else {
        panic!("missing sender journal")
    };
    let mut calls = rows.iter().filter(|tool| tool.name == WAIT);
    let call = calls.next().expect("missing sender wait");
    assert!(calls.next().is_none());
    assert_eq!((call.session_id, call.run_id), (actor.session, run_id));
    assert_eq!(call.state, ToolState::Started);
    assert!(call.arguments == *args);
    assert!(call.process.is_none() && call.result_node_id.is_none() && call.outcome.is_none());
    call.call_id.clone()
}

pub(super) async fn share(
    audit: &Traffic,
    listener: &TcpListener,
    client: &mut Client,
    first: Step,
    down: bool,
) -> Family {
    let delivery = Box::pin(start(listener, first, down)).await;
    let receiver = Step::next(listener).await;
    assert_eq!(receiver.child, down, "sender returned before the command");
    // Only the receiver's own wait result can supply its command input.
    let (_, text) = receiver.receipt(WAIT, &delivery.receive);
    let received = Step::public_label(text);
    assert!(received == delivery.label);
    let command = consume(&received);
    let family = Box::pin(snapshot(client, delivery.parent, &received)).await;
    assert_eq!(delivery.child, family.child.session);
    let (sender, recipient) = if down {
        (family.parent, family.child)
    } else {
        (family.child, family.parent)
    };
    let owner_run = sender.lease.run_id;
    let consumer_run = recipient.lease.run_id;
    Box::pin(generated::journal(
        client,
        &delivery.captured,
        owner_run,
        CAPTURE,
        &generated::editor_capture(),
        received.label(),
    ))
    .await;
    Box::pin(generated::check(
        client,
        &receiver,
        consumer_run,
        WAIT,
        &delivery.receive,
        received.label(),
    ))
    .await;
    let waiting = Box::pin(sender_wait(client, sender, &delivery.sent)).await;
    assert!(audit.approved.get().is_none() && audit.declined.get().is_none());
    receiver.tool("consume", RUN, command.clone()).await;
    let consumed = Box::pin(finish(listener, audit, &delivery, &waiting, &command, down)).await;

    Box::pin(completed(
        client,
        delivery.parent,
        delivery.child,
        family.child.lease.run_id,
    ))
    .await;
    Box::pin(drain::root(listener, client, delivery.parent)).await;
    // Match the same started sender call, not merely any successful wait.
    Box::pin(generated::journal(
        client,
        &waiting,
        owner_run,
        WAIT,
        &delivery.sent,
        CLOSED,
    ))
    .await;
    let invocation = Box::pin(generated::journal(
        client,
        &consumed,
        consumer_run,
        RUN,
        &command,
        generated::SUCCESS,
    ))
    .await;
    assert_eq!(audit.approved.get().unwrap().invocation, invocation);
    family
}

// Either participant can win the next slot. Release it immediately.
// The parent can yield once for the child's ordinary completion report.
async fn finish(
    listener: &TcpListener,
    audit: &Traffic,
    delivery: &Delivery,
    waiting: &str,
    command: &Value,
    down: bool,
) -> String {
    let mut used = None;
    let mut closed = false;
    let mut waiting_for_child = false;
    let mut child_done = false;
    for _ in 0..3 {
        let step = Step::next(listener).await;
        assert!(
            audit.approved.get().is_some(),
            "handoff returned before approval"
        );
        if step.child || !waiting_for_child {
            if step.child == down {
                assert!(used.is_none());
                used = Some(step.result(RUN, command, generated::SUCCESS).to_owned());
            } else {
                assert!(!closed);
                assert_eq!(step.result(WAIT, &delivery.sent, CLOSED), waiting);
                closed = true;
            }
        }
        if step.child {
            assert!(!child_done);
            child_done = true;
            step.done().await;
        } else if !waiting_for_child
            && !step.request["messages"]
                .to_string()
                .contains("completed its assignment")
        {
            waiting_for_child = true;
            step.tool(
                "report",
                "agent_wait",
                json!({"kind":"child","agent_id":delivery.child}),
            )
            .await;
        } else {
            assert!(closed && child_done);
            respond(step.stream, json!({"content":FINISHED}), "stop").await;
            return used.unwrap();
        }
    }
    panic!("parent did not finish after the child's report")
}
