//! The full-screen client owns the turn. Review input must never become
//! another prompt, even if a queued prompt would be consumed immediately.
use super::*;
use quip_types::secret_use::{
    Call, Exchange, GitHubRepository, NonUse, Operation, Reference, Request, Selection, Status,
};
use std::sync::Mutex;

const PROMPT: &str = "Check the latest workflow run.";

fn expected_call() -> Call {
    Call::Request(Request {
        action: Operation::LatestWorkflowRun {
            repository: GitHubRepository::new("fixture", "checks").unwrap(),
        },
        reference: None,
    })
}

pub(super) fn allowed(case: &str) -> bool {
    matches!(case, "live-allow" | "live-mixed")
}

fn expected_text(case: &str) -> &'static str {
    match case {
        case if allowed(case) => "Latest GitHub Actions run passed.",
        "live-decline" | "live-paste" | "live-resize" | "live-format" => {
            "Secret use declined. Do not retry."
        }
        _ => unreachable!(),
    }
}

pub(super) async fn answer(listener: &TcpListener, first: &Value, case: &str) {
    let (stream, next) = receive(listener).await;
    for request in [first, &next] {
        let messages = request["messages"].as_array().unwrap();
        let mut users = messages.iter().filter(|m| m["role"] == "user");
        assert!(
            users.next().unwrap()["content"]
                .to_string()
                .contains(PROMPT)
        );
        assert!(users.next().is_none());
    }
    let messages = next["messages"].as_array().unwrap();
    let mut calls = messages
        .iter()
        .filter_map(|m| m["tool_calls"].as_array())
        .flatten();
    let call = calls.next().expect("expected the model's request");
    assert!(calls.next().is_none());
    let function = &call["function"];
    let args = serde_json::from_str(function["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(
        Call::parse(function["name"].as_str().unwrap(), &args),
        Some(expected_call())
    );
    let mut results = messages.iter().filter(|m| m["role"] == "tool");
    let result = results.next().expect("expected one result");
    assert!(results.next().is_none());
    assert_eq!(
        result["tool_call_id"].as_str().unwrap(),
        call["id"].as_str().unwrap()
    );
    assert!(
        result["content"]
            .as_str()
            .unwrap()
            .contains(expected_text(case))
    );
    respond(stream, json!({"content":"Review complete."}), "stop").await;
}

// Retain only IDs, a public reference and typed decisions from the socket.
#[derive(Debug, PartialEq)]
enum Event {
    Prompt(RunId, SessionId, BranchId),
    Reserved(RunId, SessionId, BranchId, Reference),
    Published(Box<Selection>, Reference),
    UnexpectedInput,
    Claim,
    Finish(Status),
    Decline(NonUse),
}

fn reserved(message: &Message) -> Option<Reference> {
    let [ContentBlock::Text { text, .. }] = message.content.as_slice() else {
        return None;
    };
    if message != &Message::text(Role::User, text.as_str()) {
        return None;
    }
    let label = text
        .strip_prefix("Check this workflow run with ")?
        .strip_suffix('.')?;
    Reference::try_from(label.to_owned()).ok()
}

#[derive(Default)]
pub(super) struct Traffic(Mutex<Vec<Event>>);

impl Traffic {
    pub(super) fn observe(&self, action: &ClientAction) {
        let event = match action {
            ClientAction::StartTurn(request) => match &request.command {
                Command::BeginTurn {
                    id,
                    session_id,
                    branch_id,
                    message,
                    from_queue: None,
                    supersede: None,
                    ..
                } => {
                    if message == &Message::text(Role::User, PROMPT) {
                        Event::Prompt(*id, *session_id, *branch_id)
                    } else if let Some(label) = reserved(message) {
                        Event::Reserved(*id, *session_id, *branch_id, label)
                    } else {
                        Event::UnexpectedInput
                    }
                }
                _ => Event::UnexpectedInput,
            },
            ClientAction::Execute(request)
                if matches!(
                    request.command,
                    Command::QueueInput { .. }
                        | Command::QueueWorkspaceInput { .. }
                        | Command::QueueGoalInput { .. }
                ) =>
            {
                Event::UnexpectedInput
            }
            ClientAction::SteerTurn(_)
            | ClientAction::StartHeldTurn { .. }
            | ClientAction::StartFirstTurn(_) => Event::UnexpectedInput,
            ClientAction::SecretReview(exchange) => match exchange.as_ref() {
                Exchange::Publish {
                    selection,
                    references,
                    ..
                } => match references.as_slice() {
                    [reference] => Event::Published(selection.clone(), reference.clone()),
                    _ => Event::UnexpectedInput,
                },
                Exchange::Claim { .. } => Event::Claim,
                Exchange::Finish { outcome, .. } => Event::Finish(*outcome),
                Exchange::Decline { reason, .. } => Event::Decline(*reason),
                _ => return,
            },
            _ => return,
        };
        self.0.lock().unwrap().push(event);
    }

    pub(super) fn verify_family(&self, family: family::Family, case: &str) -> RunId {
        let family::Family {
            parent,
            child,
            reference,
        } = family;
        let run = parent.lease.run_id;
        let (owner, recipient) = match case {
            "family-down" | "serial-down" => (parent, child),
            "family-up" | "serial-up" | "family-withdrawn" => (child, parent),
            _ => unreachable!(),
        };
        let mut expected = vec![Event::Reserved(
            run,
            parent.session,
            parent.branch,
            reference.clone(),
        )];
        if case == "family-down" {
            expected.push(Event::Decline(NonUse::Declined));
        }
        expected.push(Event::Published(
            Box::new(Selection { owner, recipient }),
            reference,
        ));
        if case == "family-up" {
            expected.push(Event::Decline(NonUse::Declined));
        }
        expected.extend([Event::Claim, Event::Finish(Status::Offered)]);
        if case != "family-withdrawn" {
            expected.extend([Event::Claim, Event::Finish(Status::Passed)]);
        }
        assert!(
            *self.0.lock().unwrap() == expected,
            "unexpected input, selection or approval in {case}"
        );
        run
    }

    pub(super) async fn verify(
        &self,
        client: &mut Client,
        run_id: RunId,
        session: SessionId,
        branch: BranchId,
        case: &str,
    ) {
        let mut expected = vec![Event::Prompt(run_id, session, branch)];
        if allowed(case) {
            expected.extend([Event::Claim, Event::Finish(Status::Passed)]);
        } else {
            expected.push(Event::Decline(NonUse::Declined));
        }
        assert_eq!(*self.0.lock().unwrap(), expected, "{case}");
        let ServerResult::Tools(rows) = client
            .request(ClientAction::ListRunTools {
                run_id,
                after: None,
                limit: 2,
            })
            .await
            .unwrap()
        else {
            panic!("missing tools");
        };
        let [tool] = rows.as_slice() else {
            panic!("expected exactly one secret request in {case}");
        };
        assert_eq!(tool.run_id, run_id);
        assert_eq!(tool.session_id, session);
        assert_eq!(tool.effect, EffectKind::Mutating);
        assert_eq!(tool.state, ToolState::Settled);
        assert!(tool.result_node_id.is_some());
        assert_eq!(
            Call::parse(&tool.name, &tool.arguments),
            Some(expected_call())
        );
        assert_eq!(
            tool.outcome,
            Some(ToolOutcome {
                content: vec![ContentBlock::text(expected_text(case))],
                is_error: !allowed(case),
                structured_content: Value::Null,
            })
        );
    }
}
