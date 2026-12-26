//! Foreground approval in both directions. The loan cases also decline a
//! repeat. The handoff cases exercise one inference slot and a single use.
use super::*;
use quip_types::secret_use::{CAPTURE, CLEAR, Exchange, NativeBatch, NativeUse, RUN};
use std::sync::OnceLock;

mod handoff;

pub(in super::super) const DOWN: &str = "native-loan-down";
pub(in super::super) const UP: &str = "native-loan-up";
pub(in super::super) const SEND_DOWN: &str = "native-send-down";
pub(in super::super) const SEND_UP: &str = "native-send-up";
const PROMPT: &str = "Share the generated value.";
const FINISHED: &str = "Private review complete.";
const CONSUME: &str = r#"IFS= read -r x && [ "$x" = syn'the'tic-'value' ] && printf %s "$x""#;

// Only public messages reach this observer. Each participant gets its
// label through its own context, independently of this audit.
#[derive(Default)]
pub(in super::super) struct Traffic {
    stage: OnceLock<NativeBatch>,
    submitted: OnceLock<()>,
    approved: OnceLock<NativeUse>,
    declined: OnceLock<NativeUse>,
}

impl Traffic {
    pub(in super::super) fn observe(&self, action: &ClientAction) {
        let exchange = match action {
            ClientAction::StartTurn(_)
            | ClientAction::SteerTurn(_)
            | ClientAction::StartHeldTurn { .. }
            | ClientAction::StartFirstTurn(_) => panic!("unexpected extra turn"),
            ClientAction::Execute(request)
                if matches!(
                    request.command,
                    Command::QueueInput { .. }
                        | Command::QueueWorkspaceInput { .. }
                        | Command::QueueGoalInput { .. }
                ) =>
            {
                panic!("approval became input")
            }
            ClientAction::SecretReview(exchange) => exchange.as_ref(),
            _ => return,
        };
        match exchange {
            Exchange::StageNative { batch } => {
                assert!(batch.valid() && batch.revision == 0 && batch.entries.is_empty());
                assert!(self.stage.set(batch.as_ref().clone()).is_ok());
            }
            Exchange::SubmitNative {
                attachment,
                batch,
                text,
            } => {
                let stage = self.stage.get().expect("missing stage");
                assert_eq!((*attachment, *batch), (stage.attachment, stage.batch));
                assert!(text == PROMPT && stage.request(text.clone()).is_some());
                assert!(self.submitted.set(()).is_ok());
            }
            Exchange::ApproveUse { review } => {
                assert!(self.submitted.get().is_some());
                assert!(self.approved.set(review.as_ref().clone()).is_ok());
            }
            Exchange::DeclineUse { review } => {
                assert!(self.approved.get().is_some());
                assert!(self.declined.set(review.as_ref().clone()).is_ok());
            }
            Exchange::Publish { .. }
            | Exchange::Protect { .. }
            | Exchange::AnswerAsk { .. }
            | Exchange::CommitAsk { .. } => panic!("unexpected value transfer"),
            _ => {}
        }
    }

    pub(in super::super) fn verify(&self, family: &Family, case: &str) -> RunId {
        let stage = self.stage.get().unwrap();
        let parent = family.parent;
        assert_eq!(
            (stage.root, stage.branch, stage.run),
            (parent.session, parent.branch, parent.lease.run_id)
        );
        let yes = self.approved.get().expect("missing first decision");
        let no = self.declined.get();
        if matches!(case, SEND_DOWN | SEND_UP) {
            assert!(no.is_none(), "unexpected second decision");
        } else {
            let second = no.expect("missing second decision");
            assert_ne!(yes.snapshot, second.snapshot);
            assert_ne!(yes.invocation, second.invocation);
        }
        for decision in std::iter::once(yes).chain(no) {
            assert!(decision.valid());
            assert_eq!(decision.attachment, stage.attachment);
            assert_eq!(decision.parent(), parent);
            assert_eq!(decision.child(), family.child);
            assert_eq!(
                decision.selection.owner == parent,
                matches!(case, DOWN | SEND_DOWN)
            );
            assert!(decision.borrowed.as_slice() == std::slice::from_ref(&family.reference));
            assert!(decision.operation.command == CONSUME);
            assert!(decision.operation.stdin == format!("{}\n", family.reference.label()));
        }
        stage.run
    }

    pub(in super::super) async fn share(
        &self,
        listener: &TcpListener,
        client: &mut Client,
        root: SessionId,
        case: &str,
    ) -> Family {
        let first = Step::next(listener).await;
        assert!(!first.child);
        first.includes(PROMPT);
        let stage = self.stage.get().expect("missing native turn");
        assert!(self.submitted.get().is_some());
        assert_eq!(stage.root, root);
        if matches!(case, SEND_DOWN | SEND_UP) {
            return Box::pin(handoff::share(
                self,
                listener,
                client,
                first,
                case == SEND_DOWN,
            ))
            .await;
        }
        let down = case == DOWN;
        let (parent, child, label) = if down {
            Box::pin(downward(listener, client, first, stage.run)).await
        } else {
            Box::pin(upward(listener, client, first, root)).await
        };
        let family = Box::pin(snapshot(client, root, &label)).await;
        assert_eq!(family.parent.lease.run_id, stage.run);
        let recipient = if down { family.child } else { family.parent };
        let (sender, receiver) = if down {
            (parent, child)
        } else {
            (child, parent)
        };
        let receiver =
            Box::pin(self.use_twice(listener, client, receiver, recipient, &label)).await;
        let (parent, child) = if down {
            (sender, receiver)
        } else {
            (receiver, sender)
        };
        Box::pin(finish(listener, client, parent, child, &family)).await;
        family
    }

    async fn use_twice(
        &self,
        listener: &TcpListener,
        client: &mut Client,
        mut receiver: Step,
        recipient: Actor,
        label: &Reference,
    ) -> Step {
        let run = recipient.lease.run_id;
        let child = recipient.parent.is_some();
        let args = consume(label);
        for (id, expected, decision) in [
            ("consume", generated::SUCCESS, &self.approved),
            ("repeat", DECLINED, &self.declined),
        ] {
            assert!(decision.get().is_none());
            receiver.tool(id, RUN, args.clone()).await;
            receiver = Step::next(listener).await;
            assert_eq!(receiver.child, child);
            let invocation = Box::pin(generated::check(
                client, &receiver, run, RUN, &args, expected,
            ))
            .await;
            let review = decision
                .get()
                .expect("call settled without foreground decision");
            assert_eq!(review.invocation, invocation);
            assert_eq!(review.selection.recipient, recipient);
        }
        // A one-command approval never delegates management rights.
        let clear = json!({"reference":label});
        receiver.tool("clear", CLEAR, clear.clone()).await;
        let refused = Step::next(listener).await;
        assert_eq!(refused.child, child);
        Box::pin(generated::check(
            client, &refused, run, CLEAR, &clear, WITHDRAWN,
        ))
        .await;
        refused
    }
}

fn consume(label: &Reference) -> Value {
    json!({"command":CONSUME, "stdin":format!("{}\n",label.label())})
}

async fn generate(
    listener: &TcpListener,
    client: &mut Client,
    step: Step,
    run: RunId,
) -> (Step, Reference) {
    let child = step.child;
    let args = generated::editor_capture();
    step.tool("create", CAPTURE, args.clone()).await;
    let result = Step::next(listener).await;
    assert_eq!(result.child, child);
    let label = Step::public_label(result.receipt(CAPTURE, &args).1);
    Box::pin(generated::check(
        client,
        &result,
        run,
        CAPTURE,
        &args,
        label.label(),
    ))
    .await;
    (result, label)
}

async fn assign(listener: &TcpListener, parent: Step, objective: &str) -> (Step, Step) {
    parent
        .tool(
            "assign",
            "agent_spawn",
            json!({"objective":objective,"workspace":"worktree"}),
        )
        .await;
    let a = Step::next(listener).await;
    let b = Step::next(listener).await;
    assert_ne!(a.child, b.child);
    if a.child { (b, a) } else { (a, b) }
}

async fn downward(
    listener: &TcpListener,
    client: &mut Client,
    first: Step,
    run: RunId,
) -> (Step, Step, Reference) {
    let (parent, label) = Box::pin(generate(listener, client, first, run)).await;
    let objective = format!("Use the test value {}.", label.label());
    let (parent, child) = Box::pin(assign(listener, parent, &objective)).await;
    child.includes(&objective);
    (parent, child, label)
}

async fn upward(
    listener: &TcpListener,
    client: &mut Client,
    first: Step,
    root: SessionId,
) -> (Step, Step, Reference) {
    let (parent, child) = Box::pin(assign(
        listener,
        first,
        "Create a test value and report its public label.",
    ))
    .await;
    child.includes(&format!("reporting to {root}."));
    let record = Box::pin(child_info(client, root)).await;
    let ServerResult::ActiveRun(Some(run)) = Box::pin(client.request(ClientAction::GetActiveRun {
        session_id: record.id,
    }))
    .await
    .unwrap() else {
        panic!("missing child run")
    };
    let (child, label) = Box::pin(generate(listener, client, child, run.id)).await;
    let body = format!("Test value ready {}.", label.label());
    child
        .tool(
            "update",
            "agent_send",
            json!({"recipient":root,"kind":"update","body":body}),
        )
        .await;
    let sent = Step::next(listener).await;
    assert!(sent.child);
    // An ordinary step consumes the child's update. The assignment and
    // the user's message had no ID and the provider only gets this label.
    assert!(
        !parent.request["messages"]
            .to_string()
            .contains(label.label())
    );
    parent.tool("agents", "agent_list", json!({})).await;
    let received = Step::next(listener).await;
    assert!(!received.child);
    received.includes(&body);
    (received, sent, label)
}

async fn finish(
    listener: &TcpListener,
    client: &mut Client,
    parent: Step,
    child: Step,
    family: &Family,
) {
    let root = family.parent.session;
    let id = family.child.session;
    // End the parent's provider step before retiring the child's value.
    // No generation should span the removal of its active output filter.
    parent
        .tool(
            "report",
            "agent_wait",
            json!({"kind":"child","agent_id":id}),
        )
        .await;
    child.done().await;
    Box::pin(completed(client, root, id, family.child.lease.run_id)).await;
    let final_step = Step::next(listener).await;
    assert!(!final_step.child);
    respond(final_step.stream, json!({"content":FINISHED}), "stop").await;
    drain::root(listener, client, root).await;
}
