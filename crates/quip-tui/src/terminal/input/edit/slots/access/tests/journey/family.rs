//! The test operator selects the one live direct child shown on this
//! chat. Model-supplied session IDs never choose a slot or an owner.
use super::*;
use quip_types::{AgentPermissions, AgentState, RunState};

fn barrier(expected: u8) {
    let mut signal = [0];
    std::io::stdin().read_exact(&mut signal).unwrap();
    assert_eq!(signal[0], expected);
}

async fn child_actor(client: &mut Client, root: SessionId) -> Actor {
    let ServerResult::MailboxSummary(summary) = client
        .request(ClientAction::GetMailboxSummary {
            session_id: root,
            gent_secrets: false,
        })
        .await
        .unwrap()
    else {
        panic!("expected mailbox")
    };
    let [row] = summary.active_agents.as_slice() else {
        panic!("expected one live child")
    };
    assert_eq!(row.state, AgentState::Running);
    let session = row.agent_id;
    let ServerResult::Agent(agent) = client
        .request(ClientAction::GetAgent { agent_id: session })
        .await
        .unwrap()
    else {
        panic!("missing assignment")
    };
    assert_eq!(agent.id, session);
    assert_eq!((agent.parent_id, agent.root_id), (root, root));
    assert_eq!(agent.state, AgentState::Running);
    assert_eq!(agent.permissions, AgentPermissions::FULL);
    assert_eq!(row.assignment_event, Some(agent.assignment_event));
    assert!(agent.parent_goal.is_none());
    let ServerResult::ActiveRun(Some(run)) = client
        .request(ClientAction::GetActiveRun {
            session_id: session,
        })
        .await
        .unwrap()
    else {
        panic!("missing active child")
    };
    assert_eq!(row.run_id, Some(run.id));
    assert_eq!(run.state, RunState::Running);
    assert_eq!(run.session_id, session);
    assert_eq!(run.branch_id, agent.branch_id);
    Actor {
        session,
        root,
        parent: Some(root),
        branch: run.branch_id,
        assignment: agent.assignment_event,
        lease: run.lease(),
    }
}

fn verify(request: &Request, actors: Selection, purpose: Purpose) {
    assert_eq!(selection(request), actors);
    assert_eq!(request.purpose, purpose);
    assert_eq!(
        request.repository,
        Repository::new("fixture", "checks").unwrap()
    );
}

async fn withdrawn(
    mut terminal: Terminal,
    key: &SlotKey,
    client: &mut Client,
    child: Actor,
) -> Terminal {
    let terminal = timeout(Duration::from_secs(10), async {
        loop {
            let (next, request) = terminal
                .idle(sleep(Duration::from_millis(750)))
                .await
                .unwrap();
            assert!(request.is_none());
            if !next.slots.matches(key) {
                break next;
            }
            terminal = next;
        }
    })
    .await
    .expect("idle terminal retained the withdrawn offer");
    assert!(terminal.owner.pending.is_none());
    assert!(key.identity.upgrade().is_none());

    // Only acknowledge the completed child after idle removed its key.
    // Keep the same terminal connected throughout the denied redemption.
    barrier(b'-');
    let ServerResult::Agent(agent) = client
        .request(ClientAction::GetAgent {
            agent_id: child.session,
        })
        .await
        .unwrap()
    else {
        panic!("missing completed sender")
    };
    assert_eq!(agent.id, child.session);
    assert_eq!(agent.assignment_event, child.assignment);
    assert_eq!(agent.state, AgentState::Complete);
    barrier(b'.');
    let (terminal, request) = terminal.poll().await.unwrap();
    assert!(request.is_none());
    assert!(!terminal.slots.matches(key));
    terminal
}

pub(super) async fn exercise(
    mut terminal: Terminal,
    client: &mut Client,
    root: SessionId,
    branch: BranchId,
    run: RunId,
    case: &str,
) -> Terminal {
    let sender = terminal.arm_start(branch).unwrap();
    let (draft, (mut ui, reference, actors, child)) = Box::pin(terminal.draft(
        |field| async {
            let (field, ui) =
                Box::pin(fixture_entry(root, branch, field, true, foreground())).await;
            let [label]: [String; 1] = field.labels().try_into().unwrap();
            let reference = Reference::try_from(label).unwrap();
            let text = format!("Check this workflow run with {}.", reference.label());
            let turn = start(sender, root, branch, run, &text).await;
            assert_eq!((turn.session_id, turn.branch_id), (root, branch));
            let parent = Actor {
                session: root,
                root,
                parent: None,
                branch,
                assignment: 0,
                lease: turn.lease(),
            };
            barrier(b'+');
            let child = child_actor(client, root).await;
            let actors = if case == "down" {
                Selection {
                    owner: parent,
                    recipient: child,
                }
            } else {
                Selection {
                    owner: child,
                    recipient: parent,
                }
            };
            (field, (ui, reference, actors, child))
        },
        |(ui, ..)| ui.editor(),
    ))
    .await
    .unwrap();
    let (terminal, mut keys) = draft.publish(actors).await.unwrap();
    assert_eq!(keys.len(), 1);
    let key = keys.pop().unwrap();

    let (mut terminal, offer) = next(terminal).await;
    verify(&offer, actors, Purpose::Offer(reference.clone()));
    let view = terminal.propose(&key, &offer).unwrap();
    let (terminal, decision) = terminal
        .while_current(&offer, ui.answer(view, false, None))
        .await
        .unwrap();
    let terminal = terminal.offer(decision.unwrap()).await.unwrap();
    assert!(terminal.slots.matches(&key));
    if case == "withdrawn" {
        return withdrawn(terminal, &key, client, child).await;
    }

    let (mut terminal, request) = next(terminal).await;
    verify(
        &request,
        actors,
        Purpose::Redeem {
            reference,
            offer: offer.invocation,
        },
    );
    assert_ne!(request.invocation, offer.invocation);
    assert_ne!(request.snapshot, offer.snapshot);
    let view = terminal.propose(&key, &request).unwrap();
    let (terminal, decision) = terminal
        .while_current(&request, ui.answer(view, false, None))
        .await
        .unwrap();
    let terminal = Box::pin(execute(terminal, decision.unwrap(), &key, case))
        .await
        .unwrap();
    barrier(b'.');
    let (terminal, request) = terminal.poll().await.unwrap();
    assert!(request.is_none());
    assert!(!terminal.slots.matches(&key));
    terminal
}
