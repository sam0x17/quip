//! One inference slot. The provider answers whichever participant runs
//! next, using only that participant's messages and advertised tools.
use super::*;

const SELECTED: &str = "Selection ready for secret_share. Approval is still required.";
const OFFERED: &str = "Offer ready for secret_request. Approval is still required.";
const RELEASED: &str = "Offer closed. This does not confirm the result.";

struct Call {
    id: &'static str,
    name: &'static str,
    arguments: Value,
    expected: &'static str,
}

// Each actor advances on the result of its own preceding call. In
// particular, one receiving a turn first cannot peek at the other's state.
struct Script {
    peer: SessionId,
    calls: std::vec::IntoIter<Call>,
    pending: Option<Call>,
    waited: bool,
    done: bool,
}

impl Script {
    fn new(peer: SessionId, reference: &Reference, sender: bool) -> Self {
        let action = json!({
            "operation":"latest_workflow_run",
            "repository":{"owner":"fixture","name":"checks"}
        });
        let wait = |stage, expected| Call {
            id: stage,
            name: "secret_wait",
            arguments: json!({"reference":reference,"peer":peer,"stage":stage}),
            expected,
        };
        let calls = if sender {
            vec![
                wait("selection", SELECTED),
                Call {
                    id: "offer",
                    name: "secret_share",
                    arguments: json!({"reference":reference,"recipient":peer,"action":action}),
                    expected: "Offered to the named agent. Use requires a separate request and approval.",
                },
                wait("released", RELEASED),
            ]
        } else {
            vec![
                wait("offer", OFFERED),
                Call {
                    id: "use",
                    name: "secret_request",
                    arguments: json!({"reference":reference,"action":action}),
                    expected: PASSED,
                },
            ]
        };
        Self {
            peer,
            calls: calls.into_iter(),
            pending: None,
            waited: false,
            done: false,
        }
    }

    async fn answer(&mut self, step: Step) {
        assert!(!self.done, "unexpected extra generation");
        if let Some(call) = self.pending.take() {
            step.result(call.name, &call.arguments, call.expected);
        }
        if let Some(next) = self.calls.next() {
            if next.name == "secret_wait" {
                let wait = step.request["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|tool| &tool["function"])
                    .find(|tool| tool["name"] == next.name)
                    .expect("missing wait tool");
                let help = wait["description"].as_str().unwrap();
                assert!(help.contains("secret_share") && help.contains("secret_request"));
                let params = &wait["parameters"]["properties"];
                assert!(
                    params["stage"]["enum"]
                        .as_array()
                        .unwrap()
                        .contains(&next.arguments["stage"])
                );
                for field in ["reference", "peer"] {
                    assert_eq!(params[field]["type"], "string");
                }
            }
            step.tool(next.id, next.name, next.arguments.clone()).await;
            self.pending = Some(next);
        } else if !step.child
            && !self.waited
            && !step.request["messages"]
                .to_string()
                .contains("completed its assignment")
        {
            // The protected operation is over. Wait once for the child's
            // ordinary report if it didn't arrive with the last result.
            self.waited = true;
            step.tool(
                "report",
                "agent_wait",
                json!({"kind":"child","agent_id":self.peer}),
            )
            .await;
        } else {
            self.done = true;
            if step.child {
                step.done().await;
            } else {
                respond(
                    step.stream,
                    json!({"content":"Family review complete."}),
                    "stop",
                )
                .await;
            }
        }
    }
}

pub(super) fn assigned(step: &Step, assignment: &Value) -> SessionId {
    let (_, result) = step.receipt("agent_spawn", assignment);
    // The provider can wrap tool results in an untrusted-data delimiter.
    let receipt = result
        .lines()
        .find_map(|line| serde_json::from_str::<Value>(line).ok())
        .expect("missing spawn receipt");
    assert_eq!(receipt["result"]["kind"], "agent");
    serde_json::from_value(receipt["result"]["data"]["id"].clone()).unwrap()
}

fn parent_script(step: &Step, assignment: &Value, down: bool) -> Script {
    Script::new(assigned(step, assignment), &step.reference(), down)
}

pub(super) fn delegation(step: &Step) -> (SessionId, String) {
    let instruction = step.request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "system")
        .filter_map(|m| m["content"].as_str())
        .find_map(|text| {
            text.split_once("You are delegated agent ")
                .map(|(_, tail)| tail)
        })
        .expect("missing delegation");
    let (_, reports) = instruction.split_once(" reporting to ").unwrap();
    let (parent, _) = reports.split_once(". ").unwrap();
    let task = instruction
        .split_once("Delegated task (JSON string): ")
        .unwrap()
        .1;
    let task = serde_json::Deserializer::from_str(task)
        .into_iter::<String>()
        .next()
        .unwrap()
        .unwrap();
    (parent.parse().unwrap(), task)
}

fn child_script(step: &Step) -> Script {
    let (parent, task) = delegation(step);
    let reference = Step::public_label(&task);
    let role = task
        .strip_suffix(&format!(
            " {} for the latest workflow run in fixture/checks.",
            reference.label()
        ))
        .expect("unexpected assignment");
    let sender = match role {
        "Wait for my offer and use" => false,
        "Offer me" => true,
        _ => panic!("missing direction"),
    };
    Script::new(parent, &reference, sender)
}

async fn provider(
    listener: &TcpListener,
    down: bool,
    observe: oneshot::Sender<Reference>,
) -> (SessionId, SessionId) {
    let start = Step::next(listener).await;
    assert!(!start.child);
    let reference = start.reference();
    start.includes(&format!(
        "Check this workflow run with {}.",
        reference.label()
    ));
    let role = if down {
        "Wait for my offer and use"
    } else {
        "Offer me"
    };
    let assignment = json!({
        "objective":format!("{role} {} for the latest workflow run in fixture/checks.", reference.label()),
        "workspace":"worktree"
    });
    start
        .tool("assign", "agent_spawn", assignment.clone())
        .await;

    let mut observe = Some(observe);
    let (mut parent, mut child) = (None, None);
    loop {
        let step = Step::next(listener).await;
        if step.child {
            // One-way only. No observation or terminal traffic can feed
            // a decision back into this provider.
            if let Some(observe) = observe.take() {
                assert!(observe.send(reference.clone()).is_ok());
            }
            child
                .get_or_insert_with(|| child_script(&step))
                .answer(step)
                .await;
        } else {
            parent
                .get_or_insert_with(|| parent_script(&step, &assignment, down))
                .answer(step)
                .await;
        }
        if let (Some(parent), Some(child)) = (&parent, &child)
            && parent.done
            && child.done
        {
            return (child.peer, parent.peer);
        }
    }
}

// Match the exact statuses in the original leases. A wrapper, another
// tool's result or a second actor's mail cannot substitute for them.
async fn verify_calls(client: &mut Client, actor: Actor, script: Script) {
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
        panic!("missing tools")
    };
    assert!(rows.len() < 16);
    let mut protected: Vec<_> = rows
        .iter()
        .filter(|t| t.name.starts_with("secret_"))
        .collect();
    for call in script.calls {
        let index = protected
            .iter()
            .position(|t| t.name == call.name && t.arguments == call.arguments)
            .expect("missing protected call on original lease");
        let row = protected.swap_remove(index);
        assert_eq!((row.session_id, row.run_id), (actor.session, run_id));
        assert_eq!(row.state, ToolState::Settled);
        assert_eq!(row.effect, EffectKind::Mutating);
        assert!(row.result_node_id.is_some());
        let outcome = row.outcome.as_ref().unwrap();
        assert!(!outcome.is_error && outcome.structured_content.is_null());
        assert!(outcome.content == [ContentBlock::text(call.expected)]);
    }
    assert!(protected.is_empty(), "unexpected extra protected call");
}

pub(in super::super) async fn share(
    listener: &TcpListener,
    client: &mut Client,
    root: SessionId,
    down: bool,
) -> Family {
    let (observe, started) = oneshot::channel();
    let (peers, family) = tokio::join!(
        Box::pin(provider(listener, down, observe)),
        Box::pin(async { snapshot(client, root, &started.await.unwrap()).await }),
    );
    assert_eq!(peers, (family.parent.session, family.child.session));
    completed(
        client,
        root,
        family.child.session,
        family.child.lease.run_id,
    )
    .await;
    drain::root(listener, client, root).await;
    let (sender, recipient) = if down {
        (family.parent, family.child)
    } else {
        (family.child, family.parent)
    };
    for (actor, peer, offers) in [(sender, recipient, true), (recipient, sender, false)] {
        Box::pin(verify_calls(
            client,
            actor,
            Script::new(peer.session, &family.reference, offers),
        ))
        .await;
    }
    family
}
