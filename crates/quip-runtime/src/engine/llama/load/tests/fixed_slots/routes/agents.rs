//! Run ordinary turns through the daemon and fixed provider. The fixture
//! supplies router generations and model replies. The agent scheduler and
//! slot ledger own the queue.

mod independent;

use super::*;
use crate::{
    Client, EnvironmentStore, RuntimePaths, ServeOptions, engine::llama::fake_router::PendingChat,
    serve_with_options,
};
use quip_types::*;
use tokio::sync::{mpsc, oneshot};

async fn root(client: &mut Client, paths: &RuntimePaths) -> Session {
    let env = EnvironmentStore::open(&paths.state)
        .unwrap()
        .save([])
        .unwrap();
    let create = Command::CreateSession {
        id: SessionId::new(),
        branch_id: BranchId::new(),
        parent_id: None,
        cwd: paths.state.parent().unwrap().to_str().unwrap().into(),
        name: "pool fixture".into(),
        environment: Some(env),
        tools: None,
    };
    let ServerResult::Command(receipt) = client
        .request(ClientAction::Execute(Box::new(CommandRequest::new(create))))
        .await
        .unwrap()
    else {
        panic!("expected a session receipt")
    };
    let CommandResult::Session(session) = receipt.result else {
        panic!("expected a session")
    };
    session
}

async fn start(client: &mut Client, session: &Session, text: &str) -> RunId {
    let turn = Command::BeginTurn {
        id: RunId::new(),
        session_id: session.id,
        branch_id: session.active_branch,
        expected_revision: 0,
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, text),
        from_queue: None,
        supersede: None,
    };
    let ServerResult::Command(receipt) = client
        .request(ClientAction::StartTurn(Box::new(CommandRequest::new(turn))))
        .await
        .unwrap()
    else {
        panic!("expected a turn receipt")
    };
    let CommandResult::Run(run) = receipt.result else {
        panic!("expected a run")
    };
    run.id
}

async fn children(client: &mut Client, parent_id: SessionId) -> Vec<AgentRecord> {
    let ServerResult::Agents(children) = client
        .request(ClientAction::ListAgents {
            parent_id,
            after: None,
            limit: 3,
            visible_only: false,
            include_capacity: false,
        })
        .await
        .unwrap()
    else {
        panic!("expected child records")
    };
    children
}

async fn settled(client: &mut Client, run_id: RunId, expected: RunState) {
    loop {
        let ServerResult::Run(run) = client
            .request(ClientAction::GetRun { run_id })
            .await
            .unwrap()
        else {
            panic!("expected a run")
        };
        if run.state.is_terminal() || run.state == RunState::Blocked {
            assert_eq!(run.state, expected, "{:?}", run.reason);
            return;
        }
        sleep(Duration::from_millis(5)).await;
    }
}

fn child(chat: &PendingChat) -> bool {
    chat.request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| {
            m["role"] == "system" && m["content"].to_string().contains("You are delegated agent")
        })
}

const SECOND: &str = "Marker D: 555555555. Stop after the fourth code.";

async fn spawn_sibling(client: &mut Client, parent: SessionId) -> Box<AgentRecord> {
    let spawn = AgentControlRequest {
        id: CommandId::new(),
        session_id: parent,
        command: AgentUserCommand::Spawn(Box::new(AgentSpawnArgs {
            inherit_memory: false,
            context: None,
            effort: None,
            reason: None,
            name: None,
            model: None,
            permissions: None,
            objective: SECOND.into(),
            workspace: Some(AgentWorkspaceChoice::Research),
        })),
    };
    let ServerResult::AgentCommand(receipt) = client
        .request(ClientAction::AgentCommand(Box::new(spawn)))
        .await
        .unwrap()
    else {
        panic!("expected a spawn receipt")
    };
    let AgentCommandResult::Agent(waiter) = receipt.result else {
        panic!("expected an agent")
    };
    waiter
}

#[tokio::test]
async fn a_new_root_precedes_an_older_waiting_child_of_a_busy_parent() {
    // The remaining inference charges the family whether it belongs to the
    // parent itself or to an agent started through the model's spawn tool.
    for action in [Action::ReleaseChild, Action::ReleaseParent] {
        timeout(Duration::from_secs(20), exercise(action))
            .await
            .expect("before the backfill deadline");
    }
}

#[tokio::test]
async fn cancelling_a_queued_child_keeps_its_sibling_and_the_other_root() {
    timeout(Duration::from_secs(20), exercise(Action::CancelQueued))
        .await
        .unwrap();
}

#[tokio::test]
async fn cancelling_a_busy_child_moves_only_unsent_work_to_the_replacement() {
    timeout(
        crate::engine::pool::ORPHAN_AFTER + Duration::from_secs(20),
        exercise(Action::CancelActive),
    )
    .await
    .unwrap();
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    ReleaseParent,
    ReleaseChild,
    CancelQueued,
    CancelActive,
}

async fn active_run(client: &mut Client, session_id: SessionId) -> RunId {
    let ServerResult::ActiveRun(Some(run)) = client
        .request(ClientAction::GetActiveRun { session_id })
        .await
        .unwrap()
    else {
        panic!("expected an active turn")
    };
    run.id
}

async fn cancel(
    client: &mut Client,
    parent: SessionId,
    other: SessionId,
    agent_id: AgentId,
) -> Revision {
    let child = children(client, parent)
        .await
        .into_iter()
        .find(|a| a.id == agent_id)
        .unwrap();
    assert_eq!(child.state, AgentState::Running);
    let request = |session_id| {
        ClientAction::AgentCommand(Box::new(AgentControlRequest {
            id: CommandId::new(),
            session_id,
            command: AgentUserCommand::Cancel {
                agent_id,
                expected_revision: child.revision,
            },
        }))
    };
    // Even with the correct child id and revision another root cannot act.
    assert!(
        matches!(client.request(request(other)).await, Err(crate::RuntimeError::Remote(error))
        if error.code == ErrorCode::InvalidRequest && error.message.contains("direct child"))
    );
    // Retry the same operation after the revision it names has advanced.
    let authorized = request(parent);
    let ServerResult::AgentCommand(receipt) = client.request(authorized.clone()).await.unwrap()
    else {
        panic!("expected a cancellation receipt")
    };
    let ServerResult::AgentCommand(replay) = client.request(authorized).await.unwrap() else {
        panic!("expected the original cancellation receipt")
    };
    assert_eq!(replay, receipt);
    let AgentCommandResult::Agent(agent) = receipt.result else {
        panic!("expected the cancelled agent")
    };
    assert_eq!(agent.id, agent_id);
    assert_eq!(agent.state, AgentState::Cancelled);
    assert!(agent.revision > child.revision);
    agent.revision
}

fn status_mail(chat: &PendingChat) -> impl Iterator<Item = &str> {
    chat.request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| {
            let id = message["tool_call_id"].as_str()?;
            let text = message["content"].as_str()?;
            (message["role"] == "tool"
                && id.starts_with("mail_")
                && (text.contains("was cancelled:") || text.contains("completed its assignment")))
            .then_some(id)
        })
}

async fn occupy(
    requests: &mut mpsc::UnboundedReceiver<PendingChat>,
    independent: bool,
) -> (PendingChat, PendingChat) {
    let initial = requests.recv().await.unwrap();
    assert!(
        initial.request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["function"]["name"] == "agent_spawn")
    );
    let spawn = json!({"index":0,"id":"inspect","type":"function","function":{
        "name":"agent_spawn","arguments":json!({"objective":B,"workspace":"research"}).to_string()
    }});
    let reply = json!({"choices":[{"index":0,"delta":{"content":"I'll ask for a review."}}]});
    let chunk = json!({"choices":[{"index":0,"delta":{"tool_calls":[spawn]},"finish_reason":"tool_calls"}]});
    initial
        .respond
        .send(Some(format!(
            "data: {reply}\n\ndata: {chunk}\n\ndata: [DONE]\n\n"
        )))
        .unwrap();

    // The parent's next inference and its first child may arrive in either order.
    let first = requests.recv().await.unwrap();
    let next = requests.recv().await.unwrap();
    let (parent_call, active) = if child(&first) {
        (next, first)
    } else {
        (first, next)
    };
    assert!(!child(&parent_call) && child(&active));
    assert!(status_mail(&parent_call).next().is_none());
    let parent_slot = parent_call.request["id_slot"].as_u64().unwrap();
    assert!(parent_slot < 2);
    if independent {
        assert_eq!(parent_slot, 0);
        assert_eq!(active.request["id_slot"].as_u64(), Some(0));
    } else {
        assert_eq!(active.request["id_slot"].as_u64(), Some(1 - parent_slot));
    }
    assert!(active.request["messages"].to_string().contains(B));
    (parent_call, active)
}

async fn release_slot(
    action: Action,
    requests: &mut mpsc::UnboundedReceiver<PendingChat>,
    ledger: &Ledger,
    parent_call: PendingChat,
    active: PendingChat,
) {
    if action == Action::CancelQueued {
        eventually("the cancelled waiter withdrawn", || {
            ledger.activity().queued == 1
        })
        .await;
        assert_eq!(ledger.activity().in_flight, 2);
        assert!(ledger.admission_status().0);
        assert!(requests.is_empty());
    }
    let (release, keep) = if action == Action::ReleaseChild {
        (active, parent_call)
    } else {
        (parent_call, active)
    };
    let slot = &release.request["id_slot"];
    release.respond.send(None).unwrap();
    let winner = requests.recv().await.unwrap();
    assert_eq!(&winner.request["id_slot"], slot);
    assert!(
        !child(&winner) && winner.request["messages"].to_string().contains(C),
        "the root without a slot should win"
    );
    if action != Action::CancelQueued {
        assert_eq!(ledger.activity().queued, 1);
    }
    winner.respond.send(None).unwrap();
    if action != Action::CancelQueued {
        let later = requests.recv().await.unwrap();
        assert_eq!(&later.request["id_slot"], slot);
        assert!(child(&later) && later.request["messages"].to_string().contains(SECOND));
        assert_eq!(ledger.activity().queued, 0);
        later.respond.send(None).unwrap();
    }
    keep.respond.send(None).unwrap();
}

// A cancellation can wake the parent through status mail. Count actual
// delegated requests separately from those notifications.
async fn reply(mut requests: mpsc::UnboundedReceiver<PendingChat>) -> (usize, usize) {
    let (mut children, mut other) = (0, 0);
    let mut delivered = std::collections::BTreeSet::new();
    while let Some(call) = requests.recv().await {
        let body = call.request["messages"].to_string();
        if child(&call) {
            assert!(
                body.contains(SECOND),
                "an active child must never be replayed"
            );
            children += 1;
        } else if body.contains(C) {
            other += 1;
        } else {
            assert!(body.contains(A));
            // Replaying either the held turn or a previous wake would
            // contain no new status delivery, even on another worker.
            let previous = delivered.len();
            delivered.extend(status_mail(&call).map(str::to_owned));
            assert!(delivered.len() > previous, "parent replay without new mail");
        }
        call.respond.send(None).unwrap();
    }
    (children, other)
}

async fn check_children(
    client: &mut Client,
    parent: SessionId,
    turns: [(AgentId, RunId); 2],
    cancellation: Option<(AgentId, Revision)>,
) {
    let cancelled = cancellation.map(|(id, _)| id);
    for (id, run) in turns {
        let expected = if cancelled == Some(id) {
            RunState::Cancelled
        } else {
            RunState::Completed
        };
        settled(client, run, expected).await;
    }
    loop {
        let agents = children(client, parent).await;
        assert_eq!(agents.len(), 2);
        if agents.iter().all(|a| a.state.is_terminal()) {
            if let Some((id, revision)) = cancellation {
                let agent = agents.iter().find(|a| a.id == id).unwrap();
                assert_eq!(agent.revision, revision, "cancellation advanced twice");
            }
            for (id, _) in turns {
                let agent = agents.iter().find(|a| a.id == id).unwrap();
                let expected = if cancelled == Some(id) {
                    AgentState::Cancelled
                } else {
                    AgentState::Complete
                };
                assert_eq!(agent.state, expected);
            }
            return;
        }
        sleep(Duration::from_millis(5)).await;
    }
}

async fn exercise(action: Action) {
    let harness = loaded().await;
    let gate = Arc::new(harness.gate);
    let worker = FixedSlots::bind(gate.clone()).await.unwrap();
    let ledger = worker.ledger();
    let (hold, mut requests) = mpsc::unbounded_channel();
    harness.fake.with(|s| s.hold_chats = Some(hold.clone()));
    let mut config = execution(&gate, &harness.fake);
    config.exec_helper = std::env::current_exe().unwrap();
    let routes = Arc::new(controller(&gate, &harness.fake));
    config.engine_routes = Some(routes.clone());
    let dir = private_temp();
    let paths = RuntimePaths::new(dir.path().join("state"), dir.path().join("config")).unwrap();
    let (ready, started) = oneshot::channel();
    let (shutdown, stopped) = oneshot::channel::<()>();
    let options = ServeOptions {
        execution: Some(config),
        on_ready: Some(Box::new(move |_| {
            ready.send(()).unwrap();
            Ok(())
        })),
        ..Default::default()
    };
    let daemon = tokio::spawn(serve_with_options(paths.clone(), options, async {
        let _ = stopped.await;
    }));
    started.await.unwrap();
    let mut client = Client::connect(&paths).await.unwrap();
    let parent = root(&mut client, &paths).await;
    let other = root(&mut client, &paths).await;
    let parent_run = start(&mut client, &parent, A).await;
    let (parent_call, active) = occupy(&mut requests, false).await;
    let agents = children(&mut client, parent.id).await;
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].root_id, parent.id);

    // Spawn from the user's control channel while both slots are occupied.
    let waiter = spawn_sibling(&mut client, parent.id).await;
    assert_eq!(waiter.root_id, parent.id);
    assert_ne!(waiter.id, agents[0].id);
    eventually("child queued first", || ledger.activity().queued == 1).await;
    let other_run = start(&mut client, &other, C).await;
    eventually("both requests queued", || ledger.activity().queued == 2).await;
    assert_eq!(ledger.activity().in_flight, 2);
    assert!(requests.is_empty());

    let first_run = active_run(&mut client, agents[0].id).await;
    let second_run = active_run(&mut client, waiter.id).await;
    let cancelled = match action {
        Action::CancelActive => Some(agents[0].id),
        Action::CancelQueued => Some(waiter.id),
        _ => None,
    };
    let cancellation = if let Some(id) = cancelled {
        Some((id, cancel(&mut client, parent.id, other.id, id).await))
    } else {
        None
    };

    let replacement;
    let router = if action == Action::CancelActive {
        // A cancelled HTTP request may already have reached the worker.
        // Drain its sibling slot and wait for the normal retirement deadline.
        eventually("the interrupted slot draining", || {
            ledger.activity().draining == 1
        })
        .await;
        assert_eq!(routes.swap_check(), SwapCheck::Waiting);
        assert_eq!(ledger.activity().queued, 0);
        assert_eq!(ledger.activity().in_flight, 1);
        assert!(requests.is_empty());
        parent_call.respond.send(None).unwrap();
        drop(active);
        while routes.swap_check() != SwapCheck::Due {
            sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(ledger.activity().orphaned, 1);
        assert!(requests.is_empty());
        // Stand in only for the external router launch. Both waiting runs
        // must follow the new routes without a client submitting again.
        replacement = loaded().await;
        let fresh = Arc::new(replacement.gate);
        replacement.fake.with(|s| s.hold_chats = Some(hold.clone()));
        let worker = FixedSlots::bind(fresh.clone()).await.unwrap();
        let (inference, capacity) = generation(&fresh, &replacement.fake);
        routes.relaunch(inference, capacity);
        Some((&replacement.fake, worker))
    } else {
        release_slot(action, &mut requests, ledger, parent_call, active).await;
        None
    };

    let replies = tokio::spawn(reply(requests));
    settled(&mut client, other_run, RunState::Completed).await;
    settled(&mut client, parent_run, RunState::Completed).await;
    check_children(
        &mut client,
        parent.id,
        [(agents[0].id, first_run), (waiter.id, second_run)],
        cancellation,
    )
    .await;
    shutdown.send(()).unwrap();
    daemon.await.unwrap().unwrap();
    assert!(ledger.activity().drained());
    harness.fake.with(|s| s.hold_chats = None);
    drop(hold);
    if let Some((router, worker)) = router {
        assert!(worker.ledger().activity().drained());
        router.with(|s| s.hold_chats = None);
        assert_eq!(harness.fake.with(|s| s.chats.len()), 3);
        assert_eq!(replies.await.unwrap(), (1, 1));
    } else {
        assert_eq!(replies.await.unwrap(), (0, 0));
    }
}
