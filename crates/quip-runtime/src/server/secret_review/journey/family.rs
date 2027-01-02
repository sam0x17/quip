//! A real assignment on an independent checkout. A writable shared child
//! would have to wait for the parent to release its working directory.
use super::*;
use quip_types::secret_use::{Actor, Reference};
use tokio::process::ChildStdin;

mod drain;
pub(super) mod generated;
pub(super) mod loan;
pub(super) mod serial;

const DECLINED: &str = "Secret use declined. Do not retry.";
const WITHDRAWN: &str = "Secret review is no longer valid. Do not retry.";
const PASSED: &str = "Latest GitHub Actions run passed.";

/// Snapshot from the actual sessions, independent of the terminal's
/// selection. Both runs stay live through publication.
pub(super) struct Family {
    pub(super) parent: Actor,
    pub(super) child: Actor,
    pub(super) reference: Reference,
}

async fn actors(
    client: &mut Client,
    agent: &AgentRecord,
    child: &Run,
    reference: &Reference,
) -> Family {
    let root = agent.root_id;
    let ServerResult::ActiveRun(Some(parent)) = client
        .request(ClientAction::GetActiveRun { session_id: root })
        .await
        .unwrap()
    else {
        panic!("missing parent lease");
    };
    assert_eq!(parent.session_id, root);
    assert_eq!(parent.state, RunState::Running);
    assert_eq!(child.state, RunState::Running);
    assert_eq!(
        (child.session_id, child.branch_id),
        (agent.id, agent.branch_id)
    );
    assert_eq!(agent.permissions, AgentPermissions::FULL);
    assert!(agent.parent_goal.is_none());
    assert_ne!(agent.assignment_event, 0);
    Family {
        parent: Actor {
            session: root,
            root,
            parent: None,
            branch: parent.branch_id,
            assignment: 0,
            lease: parent.lease(),
        },
        child: Actor {
            session: agent.id,
            root,
            parent: Some(root),
            branch: agent.branch_id,
            assignment: agent.assignment_event,
            lease: child.lease(),
        },
        reference: reference.clone(),
    }
}

pub(super) async fn project(directory: &Path) {
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.name", "Fixture"],
        &["config", "user.email", "fixture@example.invalid"],
        &["commit", "-q", "--allow-empty", "-m", "Initial fixture"],
    ] {
        let result = Process::new("git")
            .env_clear()
            .env("HOME", directory)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(directory)
            .args(args)
            .output()
            .await
            .unwrap();
        assert!(result.status.success(), "failed to create private fixture");
    }
}

struct Step {
    stream: TcpStream,
    child: bool,
    request: Value,
}

impl Step {
    async fn separate_entry(self, listener: &TcpListener) -> Self {
        let child = self.child;
        let arguments = json!({"action":{
            "operation":"latest_workflow_run", "repository":{"owner":"fixture","name":"unrelated"}
        }});
        self.tool("separate", "secret_request", arguments.clone())
            .await;
        let next = Self::next(listener).await;
        assert_eq!(next.child, child);
        let expected = if child {
            "Secret operation unavailable."
        } else {
            DECLINED
        };
        next.result("secret_request", &arguments, expected);
        next
    }

    async fn next(listener: &TcpListener) -> Self {
        let incoming = timeout(Duration::from_secs(8), listener.accept())
            .await
            .expect("missing provider request");
        Self::read(incoming.unwrap().0).await
    }

    async fn read(stream: TcpStream) -> Self {
        let (stream, request) = read_request(stream).await;
        let child = request["messages"].as_array().unwrap().iter().any(|m| {
            m["role"] == "system" && m["content"].to_string().contains("You are delegated agent")
        });
        Self {
            stream,
            child,
            request,
        }
    }

    fn includes(&self, expected: &str) {
        assert!(
            self.request["messages"].to_string().contains(expected),
            "missing {expected}"
        );
    }

    // The executor replaces provider IDs when it accepts a call. Match
    // the newest result to that durable ID, even after an earlier refusal.
    fn result(&self, name: &str, arguments: &Value, expected: &str) -> &str {
        let (id, text) = self.receipt(name, arguments);
        assert!(text.contains(expected), "unexpected result for {name}");
        id
    }

    fn receipt(&self, name: &str, arguments: &Value) -> (&str, &str) {
        let messages = self.request["messages"].as_array().unwrap();
        // A child completion can append a mailbox call and result too.
        let (index, latest) = messages
            .iter()
            .enumerate()
            .rfind(|(_, m)| {
                m["role"] == "assistant" && m["tool_calls"][0]["function"]["name"] == name
            })
            .unwrap();
        let [call] = latest["tool_calls"].as_array().unwrap().as_slice() else {
            panic!("expected one call");
        };
        let id = call["id"].as_str().unwrap();
        assert!(!id.is_empty());
        let args = call["function"]["arguments"].as_str().unwrap();
        assert!(serde_json::from_str::<Value>(args).is_ok_and(|a| a == *arguments));
        let mut matching = messages[index + 1..]
            .iter()
            .filter(|m| m["role"] == "tool" && m["tool_call_id"] == id);
        let result = matching.next().expect("missing result for latest call");
        assert!(matching.next().is_none());
        (id, result["content"].as_str().unwrap())
    }

    fn reference(&self) -> Reference {
        let messages = self.request["messages"].as_array().unwrap();
        let text =
            messages.iter().rev().find(|m| m["role"] == "user").unwrap()["content"].to_string();
        Self::public_label(&text)
    }

    fn public_label(text: &str) -> Reference {
        let start = text.rfind("{{SECRET_ID=").expect("missing reference");
        let end = start + text[start..].find("}}").unwrap() + 1;
        Reference::try_from(text[start..=end].to_owned()).unwrap()
    }

    async fn tool(self, id: &str, name: &str, arguments: Value) {
        let tools = self.request["tools"].as_array().unwrap();
        assert!(
            tools.iter().any(|t| t["function"]["name"] == name),
            "missing {name}, child = {}",
            self.child
        );
        let call = json!({"index":0, "type":"function","id":id,
            "function":{"name":name, "arguments":arguments.to_string()}});
        let mut response = json!({"tool_calls":[call]});
        if !self.child {
            response["content"] = json!("I'll check.");
        }
        respond(self.stream, response, "tool_calls").await;
    }

    async fn done(self) {
        respond(self.stream, json!({"content":"Review finished."}), "stop").await;
    }
}

async fn verify_repeat(
    client: &mut Client,
    recipient: Actor,
    arguments: &Value,
    used: &str,
    repeat: &str,
) {
    assert_ne!(used, repeat);
    let run_id = recipient.lease.run_id;
    let ServerResult::Tools(rows) = client
        .request(ClientAction::ListRunTools {
            run_id,
            after: None,
            limit: 16,
        })
        .await
        .unwrap()
    else {
        panic!("missing recipient tools");
    };
    for (id, expected, error) in [(used, PASSED, false), (repeat, WITHDRAWN, true)] {
        let mut matching = rows.iter().filter(|t| t.call_id == id);
        let tool = matching.next().expect("missing recipient call");
        assert!(matching.next().is_none());
        assert_eq!((tool.run_id, tool.session_id), (run_id, recipient.session));
        assert_eq!(tool.name, "secret_request");
        assert!(tool.arguments == *arguments);
        assert_eq!(tool.state, ToolState::Settled);
        assert_eq!(tool.effect, EffectKind::Mutating);
        assert!(tool.result_node_id.is_some());
        let outcome = tool.outcome.as_ref().expect("unsettled recipient call");
        assert_eq!(outcome.is_error, error);
        assert!(outcome.structured_content.is_null());
        assert!(outcome.content == [ContentBlock::text(expected)]);
    }
}

async fn child_info(client: &mut Client, root: SessionId) -> AgentRecord {
    let ServerResult::Agents(mut children) = client
        .request(ClientAction::ListAgents {
            parent_id: root,
            after: None,
            limit: 2,
            visible_only: false,
            include_capacity: false,
        })
        .await
        .unwrap()
    else {
        panic!("missing children")
    };
    assert_eq!(children.len(), 1);
    let record = children.pop().unwrap();
    assert_eq!(record.parent_id, root);
    assert_eq!(record.root_id, root);
    record
}

async fn completed(client: &mut Client, root: SessionId, child: SessionId, run_id: RunId) {
    loop {
        let record = child_info(client, root).await;
        assert_eq!(record.id, child);
        if record.state.is_terminal() {
            assert_eq!(record.state, AgentState::Complete);
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
    let ServerResult::Run(run) = client
        .request(ClientAction::GetRun { run_id })
        .await
        .unwrap()
    else {
        panic!("missing child run")
    };
    assert_eq!(run.state, RunState::Completed);
    assert!(client.unknown_tools(child).await.unwrap().is_empty());
}

async fn snapshot(client: &mut Client, root: SessionId, reference: &Reference) -> Family {
    let agent = child_info(client, root).await;
    assert_eq!(agent.state, AgentState::Running);
    let ServerResult::ActiveRun(Some(run)) = client
        .request(ClientAction::GetActiveRun {
            session_id: agent.id,
        })
        .await
        .unwrap()
    else {
        panic!("missing child lease")
    };
    assert!(matches!(agent.workspace, AgentWorkspace::Worktree { .. }));
    actors(client, &agent, &run, reference).await
}

pub(super) async fn share(
    listener: &TcpListener,
    client: &mut Client,
    root: SessionId,
    case: &str,
    signal: &mut ChildStdin,
    audit: &Audit,
) -> Option<Family> {
    let interactive = audit.live.is_some();
    let case = case.strip_prefix("family-").unwrap_or(case);
    let first = Step::next(listener).await;
    assert!(!first.child);
    let reference = first.reference();
    if interactive {
        first.includes(&format!(
            "Check this workflow run with {}.",
            reference.label()
        ));
    }
    let first = if interactive && case == "down" {
        Box::pin(first.separate_entry(listener)).await
    } else {
        first
    };
    first.tool("assign", "agent_spawn", json!({
        "objective":format!("Review the latest workflow run for fixture/checks using {}.", reference.label()),
        "workspace":"worktree",
    })).await;
    let a = Step::next(listener).await;
    let b = Step::next(listener).await;
    assert_ne!(a.child, b.child);
    let (parent, child) = if a.child { (b, a) } else { (a, b) };
    child.includes(reference.label());
    let family = snapshot(client, root, &reference).await;
    let child_id = family.child.session;
    let run_id = family.child.lease.run_id;
    let child = if !interactive && case == "down" {
        // The scripted terminal still owns an unrelated, unsubmitted draft.
        Box::pin(child.separate_entry(listener)).await
    } else {
        child
    };
    if !interactive {
        // Only a barrier. The scripted terminal chooses the owner using
        // the two live runs and the assignment on its own socket.
        signal.write_all(b"+").await.unwrap();
    }
    timeout(Duration::from_secs(5), audit.published.notified())
        .await
        .expect("missing publication");
    let down = case == "down";
    let parent = if interactive && case == "up" {
        Box::pin(parent.separate_entry(listener)).await
    } else {
        parent
    };
    let child = if interactive && case == "up" {
        // Unsupported entry cannot take the child's published selection.
        Box::pin(child.separate_entry(listener)).await
    } else {
        child
    };
    let (sender, recipient, to) = if down {
        (parent, child, child_id)
    } else {
        (child, parent, root)
    };
    let action =
        json!({"operation":"latest_workflow_run","repository":{"owner":"fixture","name":"checks"}});
    let redeem = json!({"reference":reference, "action":action});
    let offer = json!({"reference":reference,"recipient":to,"action":action});
    sender.tool("offer", "secret_share", offer.clone()).await;
    let offered = Step::next(listener).await;
    assert_eq!(offered.child, !down);
    offered.result("secret_share", &offer, "Offered to the named agent.");
    let parent = if case == "withdrawn" {
        // Require the idle poll to retain the offer while both leases
        // are live, then observe its removal when the sender finishes.
        timeout(Duration::from_secs(5), audit.retained_offer.notified())
            .await
            .expect("idle poll did not retain the live offer");
        offered.done().await;
        completed(client, root, child_id, run_id).await;
        timeout(Duration::from_secs(5), audit.empty_after_offer.notified())
            .await
            .expect("withdrawal missing from idle poll");
        if !interactive {
            // The scripted terminal queries the completed agent only
            // after checking that its local slot has disappeared. The
            // interactive driver checks the withdrawal on screen.
            signal.write_all(b"-").await.unwrap();
            timeout(
                Duration::from_secs(5),
                audit.terminal_checked_child.notified(),
            )
            .await
            .expect("terminal did not acknowledge local withdrawal");
        }
        recipient
            .tool("withdrawn", "secret_request", redeem.clone())
            .await;
        let denied = Step::next(listener).await;
        assert!(!denied.child);
        denied.result("secret_request", &redeem, WITHDRAWN);
        denied
    } else {
        let recipient = if interactive && down {
            // Fresh entry is unavailable even to the recipient of a live
            // offer. The next request must still redeem that exact offer.
            Box::pin(recipient.separate_entry(listener)).await
        } else {
            recipient
        };
        recipient
            .tool("use", "secret_request", redeem.clone())
            .await;
        let used = Step::next(listener).await;
        assert_eq!(used.child, down);
        let use_id = used.result("secret_request", &redeem, PASSED).to_owned();
        // Both leases and the terminal are still live. The same reference
        // in a fresh tool call cannot spend or prompt a second time.
        used.tool("repeat", "secret_request", redeem.clone()).await;
        let denied = Step::next(listener).await;
        assert_eq!(denied.child, down);
        let repeat_id = denied.result("secret_request", &redeem, WITHDRAWN);
        let actor = if down { family.child } else { family.parent };
        Box::pin(verify_repeat(client, actor, &redeem, &use_id, repeat_id)).await;
        let (parent, child) = if down {
            (offered, denied)
        } else {
            (denied, offered)
        };
        child.done().await;
        completed(client, root, child_id, run_id).await;
        parent
    };
    assert!(!parent.child);
    if interactive {
        respond(
            parent.stream,
            json!({"content":"Family review complete."}),
            "stop",
        )
        .await;
    } else {
        signal.write_all(b".").await.unwrap();
        parent.done().await;
    }
    drain::root(listener, client, root).await;
    interactive.then_some(family)
}

#[cfg(all(
    feature = "review-fixtures",
    any(target_os = "linux", target_os = "macos")
))]
pub(super) async fn installed_run(
    listener: &TcpListener,
    client: &mut Client,
    root: SessionId,
    run: RunId,
    previous: Option<Reference>,
) -> Reference {
    use quip_types::secret_use::RUN;
    let first = Step::next(listener).await;
    first.includes("Check this value ");
    let tools = first.request["tools"].as_array().unwrap();
    let named = |name: &str| tools.iter().find(|tool| tool["function"]["name"] == name);
    assert!(named(secret_use::SHARE).is_none() && named(secret_use::REQUEST).is_none());
    let wait = &named(secret_use::WAIT).unwrap()["function"];
    assert_eq!(
        wait["parameters"]["properties"]["stage"]["enum"],
        json!(["send", "receive"])
    );
    assert!(!wait["description"].as_str().unwrap().contains("GitHub"));
    let label = first.reference();
    let (first, expected) = if let Some(old) = previous {
        assert!(old != label);
        let args = json!({"command":"cat", "stdin":old.label()});
        first.tool("expired", RUN, args.clone()).await;
        let denied = Step::next(listener).await;
        Box::pin(generated::check(
            client, &denied, run, RUN, &args, WITHDRAWN,
        ))
        .await;
        (denied, "replacement-")
    } else {
        (first, "synthetic-")
    };
    // Check actual delivery and deliberately reflect the value. The
    // result and every subsequent provider request must stay public.
    let args = json!({
       "command":format!(r#"IFS= read -r line && [ "$line" = {expected}'value' ] && printf '%s' "$line""#),
       "stdin": format!("{}\n", label.label()),
    });
    first.tool("mounted", RUN, args.clone()).await;
    let receipt = Step::next(listener).await;
    generated::check(client, &receipt, run, RUN, &args, generated::SUCCESS).await;
    receipt.done().await;
    drain::root(listener, client, root).await;
    label
}
