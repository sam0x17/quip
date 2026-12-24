use super::*;
use quip_store::{MailView, RunFence};

fn assignment(child: &AgentRecord) -> (AgentId, EventSequence) {
    (child.id, child.assignment_event)
}

#[test]
fn parent_close_cancels_paused_child_and_descendants_and_recovers_exact_receipt() {
    let mut f = Fixture::new();
    let root = f.root;
    let child = f.spawn(root);
    let nested = f.spawn(child.id);
    let sibling = f.spawn(root);
    let lease = f.run(root, f.branch);
    let actor = AgentActor::Session { id: root, lease };
    f.operation(actor, &change(&child, AgentState::Paused))
        .unwrap();
    let paused = f.store.get_agent(child.id).unwrap();
    let call = tool_call(
        &mut f,
        lease,
        "agent_interrupt",
        serde_json::json!({"agent_id": child.id, "mode": "close"}),
        EffectKind::Mutating,
    );
    let request = AgentRequest {
        id: CommandId(call.0),
        command: AgentCommand::Update {
            id: child.id,
            expected_revision: paused.revision,
            state: AgentState::Cancelled,
            reason: Some(REQUESTED_CANCELLATION_REASON.into()),
            result: None,
        },
    };
    let receipt = f.operation(actor, &request).unwrap().outcome;
    f.reopen();
    assert_eq!(
        f.store.recover_interrupted(13).unwrap()[0].state,
        RunState::Interrupted
    );
    let tool = f.store.get_tool(call).unwrap();
    assert_eq!(tool.state, ToolState::Settled);
    let outcome = tool.outcome.unwrap();
    assert!(!outcome.is_error);
    assert_eq!(outcome.structured_content, serde_json::json!(receipt));
    for id in [child.id, nested.id] {
        let closed = f.store.get_agent(id).unwrap();
        assert_eq!(closed.state, AgentState::Cancelled);
        assert_eq!(closed.pause_cause, None);
    }
    assert_eq!(f.store.get_agent(sibling.id).unwrap(), sibling);
    let event = f.store.last_event_sequence().unwrap();
    assert!(f.store.recover_interrupted(14).unwrap().is_empty());
    assert_eq!(f.store.last_event_sequence().unwrap(), event);
    f.store.check_consistency().unwrap();
}

#[test]
fn an_old_pause_call_cannot_recover_from_a_close_receipt_or_vice_versa() {
    for close in [false, true] {
        let mut f = Fixture::new();
        let root = f.root;
        let child = f.spawn(root);
        let lease = f.run(root, f.branch);
        let mut args = serde_json::json!({"agent_id": child.id, "reason": "Requested."});
        let state = if close {
            args["mode"] = "close".into();
            AgentState::Paused
        } else {
            AgentState::Cancelled
        };
        let call = tool_call(&mut f, lease, "agent_interrupt", args, EffectKind::Mutating);
        f.operation(
            AgentActor::Session { id: root, lease },
            &AgentRequest {
                id: CommandId(call.0),
                command: AgentCommand::Update {
                    id: child.id,
                    expected_revision: child.revision,
                    state,
                    reason: Some("Requested.".into()),
                    result: None,
                },
            },
        )
        .unwrap();
        f.reopen();
        assert_eq!(
            f.store.recover_interrupted(13).unwrap()[0].state,
            RunState::Blocked
        );
        assert_eq!(
            f.store.get_tool(call).unwrap().state,
            ToolState::OutcomeUnknown
        );
    }
}

#[test]
fn stop_follows_displayed_assignments_across_phase_changes_and_fences_descendants() {
    let mut f = Fixture::new();
    let root = f.root;
    let child = f.spawn(root);
    let view = MailView::running(PausedRootMail::Hold);
    let shown = f
        .store
        .mailbox_summary(root, view, 3)
        .unwrap()
        .active_agents;
    let targets = [(shown[0].agent_id, shown[0].assignment_event.unwrap())];
    assert_eq!(targets, [assignment(&child)]);

    // Work may advance and new children may appear before the stop commits.
    let first = f.run_agent(&child);
    let nested = f.spawn(child.id);
    let second = f.run_agent(&nested);
    let later = f.spawn(root);
    assert_eq!(f.store.cancel_active_agents(root, &targets, 10).unwrap(), 1);
    for (id, lease) in [(child.id, first), (nested.id, second)] {
        assert_eq!(f.store.get_agent(id).unwrap().state, AgentState::Cancelled);
        assert_eq!(f.store.run_fence(lease.run_id).unwrap(), RunFence::Stop);
    }
    assert_eq!(f.store.get_agent(later.id).unwrap(), later);
    assert_eq!(f.store.mailbox_cursor(root).unwrap().accepted, 0);
    let before = f.store.last_event_sequence().unwrap();
    f.reopen();
    assert_eq!(f.store.cancel_active_agents(root, &targets, 11).unwrap(), 0);
    assert_eq!(f.store.last_event_sequence().unwrap(), before);
    f.store.check_consistency().unwrap();
}

#[test]
fn stopping_after_a_pause_does_not_resume_the_chat() {
    let mut f = Fixture::new();
    let root = f.root;
    let child = f.spawn(root);
    let nested = f.spawn(child.id);
    let lease = f.run(root, f.branch);
    for target in [&nested, &child] {
        f.operation(AgentActor::User, &change(target, AgentState::Paused))
            .unwrap();
    }
    run_state(&mut f, lease, RunState::Paused);
    let accepted = f.store.mailbox_cursor(root).unwrap().accepted;
    f.store
        .cancel_active_agents(root, &[assignment(&child)], 11)
        .unwrap();
    for id in [child.id, nested.id] {
        let cancelled = f.store.get_agent(id).unwrap();
        assert_eq!(cancelled.state, AgentState::Cancelled);
        assert_eq!(cancelled.pause_cause, None);
    }
    assert_eq!(f.store.mailbox_cursor(root).unwrap().accepted, accepted);
    assert_eq!(
        f.store.get_run(lease.run_id).unwrap().state,
        RunState::Paused
    );
    f.store.check_consistency().unwrap();
}

#[test]
fn legacy_assignments_use_the_same_zero_default_in_the_summary_and_the_stop() {
    let mut f = Fixture::new();
    let root = f.root;
    let child = f.spawn(root);
    rusqlite::Connection::open(&f.path)
        .unwrap()
        .execute(
            "UPDATE agents SET record=json_remove(record, '$.assignment_event') WHERE id=?1",
            [child.id.to_string()],
        )
        .unwrap();
    let view = MailView::running(PausedRootMail::Hold);
    let shown = f
        .store
        .mailbox_summary(root, view, 3)
        .unwrap()
        .active_agents;
    assert_eq!(shown[0].assignment_event, Some(0));
    assert_eq!(
        f.store
            .cancel_active_agents(root, &[(child.id, 0)], 11)
            .unwrap(),
        1
    );
}

#[test]
fn stop_rejects_a_changed_or_invalid_batch_without_cancelling_any_child() {
    let mut f = Fixture::new();
    let root = f.root;
    let first = f.spawn(root);
    let next = f.spawn(root);
    let nested = f.spawn(first.id);
    let a = assignment(&first);
    let b = assignment(&next);
    f.operation(AgentActor::Controller, &change(&next, AgentState::Complete))
        .unwrap();
    assert_eq!(f.store.cancel_active_agents(root, &[b], 10).unwrap(), 0);
    f.operation(
        AgentActor::User,
        &send(
            root,
            next.id,
            MailKind::Redirect,
            None,
            "Check another file.",
        ),
    )
    .unwrap();
    let reopened = f.store.get_agent(next.id).unwrap();
    assert_ne!(assignment(&reopened), b);
    let before = f.store.last_event_sequence().unwrap();
    for invalid in [
        vec![],
        vec![a, a],
        vec![a; usize::from(AgentSettings::MAX_FAN_OUT) + 1],
        vec![a, assignment(&nested)],
        vec![a, (AgentId::new(), 0)],
        vec![a, b],
    ] {
        assert!(f.store.cancel_active_agents(root, &invalid, 12).is_err());
        assert_eq!(f.store.last_event_sequence().unwrap(), before);
        assert_eq!(f.store.get_agent(first.id).unwrap(), first);
        assert_eq!(f.store.get_agent(nested.id).unwrap(), nested);
        assert_eq!(f.store.get_agent(next.id).unwrap(), reopened);
    }
    let valid = [a, assignment(&reopened)];
    assert_eq!(f.store.cancel_active_agents(root, &valid, 13).unwrap(), 2);
    f.store.check_consistency().unwrap();
}

#[test]
fn stop_retires_only_the_matching_wait_and_does_not_wake_the_parent() {
    check_matching_wait(false);
}

#[test]
fn parent_close_retires_only_its_own_child_or_answer_wait_without_waking() {
    check_matching_wait(true);
}

fn check_matching_wait(parent_close: bool) {
    for answer in [false, true] {
        let mut f = Fixture::new();
        let root = f.root;
        let child = f.spawn(root);
        let other = f.spawn(root);
        let lease = f.run(root, f.branch);
        let wait = if answer {
            let question = accepted(
                f.operation(
                    AgentActor::Session { id: root, lease },
                    &send(root, child.id, MailKind::Question, None, "Status?"),
                )
                .unwrap(),
            );
            AgentWait::Answer {
                correlation_id: question.context.id,
                timeout_seconds: Some(10),
            }
        } else {
            AgentWait::Child {
                agent_id: child.id,
                timeout_seconds: None,
            }
        };
        let call = tool_call(
            &mut f,
            lease,
            "agent_wait",
            serde_json::json!(wait),
            EffectKind::Mutating,
        );
        assert!(f.store.register_agent_wait(lease, call, &wait, 9).unwrap());
        settle_wait(&mut f, lease, call);
        let next = parent_close.then(|| f.run(root, f.branch));
        let close = |f: &mut Fixture, agent: &AgentRecord, now| {
            if let Some(lease) = next {
                f.operation(
                    AgentActor::Session { id: root, lease },
                    &change(agent, AgentState::Cancelled),
                )
                .unwrap();
            } else {
                f.store
                    .cancel_active_agents(root, &[assignment(agent)], now)
                    .unwrap();
            }
        };
        close(&mut f, &other, 11);
        assert_eq!(f.store.agent_wait(root).unwrap(), Some(wait));
        close(&mut f, &child, 12);
        if let Some(lease) = next {
            run_state(&mut f, lease, RunState::Completed);
        }
        f.reopen();
        assert_eq!(f.store.agent_wait(root).unwrap(), None);
        assert_eq!(f.store.send_due_agent_notices(20_000).unwrap(), None);
        assert!(!f.store.agent_wake_pending(root).unwrap());
        assert!(
            f.store
                .claim_agent_turn(root, "fixture-qwen", 20_001)
                .unwrap()
                .is_none()
        );
        assert_eq!(f.store.mailbox_cursor(root).unwrap().accepted, 0);
        f.store.check_consistency().unwrap();
    }
}

#[test]
fn stopping_agents_keeps_an_unrelated_timer() {
    let mut f = Fixture::new();
    let root = f.root;
    let child = f.spawn(root);
    let lease = f.run(root, f.branch);
    let timer = timers::arm(&mut f, lease, 10);
    run_state(&mut f, lease, RunState::Completed);
    f.store
        .cancel_active_agents(root, &[assignment(&child)], 11)
        .unwrap();
    assert_eq!(f.store.send_due_agent_notices(12).unwrap(), Some(1010));
    assert!(f.store.cancel_timer(root, timer).unwrap());
    f.store.check_consistency().unwrap();
}
