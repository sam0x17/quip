//! Lost setup after candidacy must leave the original wake and control intact.

use super::*;
use AgentSetupFailure::{FailFresh, Held, Notified};
use quip_store::{AgentClaim, AgentSetupFailure, JobEnding, JobLimits, MailView};

fn refusal(f: &mut Fixture, child: &AgentRecord) -> AgentSetupFailure {
    f.store
        .agent_setup_failed(child, MailView::running(PausedRootMail::OneTurn), 14)
        .unwrap()
}

fn wait_for_child(f: &mut Fixture, child: AgentId) -> AgentWait {
    let lease = f.run(f.root, f.branch);
    let wait = AgentWait::Child {
        agent_id: child,
        timeout_seconds: None,
    };
    let call = tool_call(
        f,
        lease,
        "agent_wait",
        serde_json::to_value(wait).unwrap(),
        EffectKind::ReadOnly,
    );
    assert!(f.store.register_agent_wait(lease, call, &wait, 9).unwrap());
    settle_wait(f, lease, call);
    wait
}

#[test]
fn setup_only_fails_an_untouched_assignment() {
    let mut f = Fixture::new();
    let root = f.root;
    let child = f.spawn(root);
    assert_eq!(
        f.store
            .agent_setup_failed(&child, MailView::STOPPED, 10)
            .unwrap(),
        Held
    );
    assert_eq!(refusal(&mut f, &child), FailFresh);

    // Accepting this question does not change the assignment revision.
    f.operation(
        AgentActor::User,
        &send(root, child.id, MailKind::Question, None, "Ready?"),
    )
    .unwrap();
    assert_eq!(f.store.get_agent(child.id).unwrap(), child);
    assert!(f.store.agent_wake_pending(child.id).unwrap());
    assert_eq!(refusal(&mut f, &child), Held);
    assert!(f.store.agent_wake_pending(child.id).unwrap());
    assert!(!f.store.agent_wake_pending(root).unwrap());

    let another = f.spawn(root);
    f.operation(
        AgentActor::Controller,
        &change(&another, AgentState::Failed),
    )
    .unwrap();
    f.operation(
        AgentActor::User,
        &send(root, another.id, MailKind::Redirect, None, "New assignment"),
    )
    .unwrap();
    let reopened = f.store.get_agent(another.id).unwrap();
    assert_eq!(reopened.state, AgentState::Pending);
    assert_eq!(refusal(&mut f, &another), Held);
    assert_eq!(refusal(&mut f, &reopened), Held);
    assert!(f.store.agent_wake_pending(another.id).unwrap());
}

#[test]
fn setup_respects_a_pause_even_while_the_root_borrows_its_run_to_answer() {
    let mut f = Fixture::new();
    let root = f.root;
    let child = f.spawn(root);
    let sibling = f.spawn(root);
    let lease = f.run(root, f.branch);
    run_state(&mut f, lease, RunState::Paused);
    assert_eq!(refusal(&mut f, &child), Held);
    f.operation(
        AgentActor::User,
        &send(sibling.id, root, MailKind::Question, None, "Ready?"),
    )
    .unwrap();
    let AgentClaim::Started(answer) = f
        .store
        .try_claim_agent_turn_with(root, "fixture-qwen", PausedRootMail::OneTurn, 12)
        .unwrap()
    else {
        panic!("expected an answer run");
    };
    assert_eq!(answer.run.id, lease.run_id);
    assert_eq!(
        answer.answer.unwrap().resumed.unwrap().state,
        RunState::Paused
    );
    assert_eq!(refusal(&mut f, &child), Held);
    assert_eq!(f.store.get_agent(child.id).unwrap(), child);
}

#[test]
fn a_waiting_parent_hears_once_about_a_job_exit_the_child_cannot_read() {
    let mut f = Fixture::new();
    let root = f.root;
    let child = f.spawn(root);
    let lease = f.run_agent(&child);
    let tool = jobs::started_bash(&mut f, lease, "detached");
    let mut job = jobs::job(&f, lease, tool);
    job.session_id = child.id;
    assert!(f.store.record_job(&job, JobLimits::default(), 4).unwrap());
    settle_wait(&mut f, lease, tool);
    let running = f.store.get_agent(child.id).unwrap();
    f.operation(
        AgentActor::Controller,
        &change(&running, AgentState::Waiting),
    )
    .unwrap();
    let waiting = f.store.get_agent(child.id).unwrap();
    let wait = wait_for_child(&mut f, child.id);
    assert_eq!(refusal(&mut f, &waiting), Held, "the job has not ended");
    assert!(!f.store.agent_wake_pending(root).unwrap());
    let ending = JobEnding::Exited {
        exit_code: Some(0),
        timed_out: false,
        killed: false,
        by_user: false,
        tail: "private output".into(),
        output: None,
        notes: Vec::new(),
    };
    f.store.end_job(job.id, &ending, 13).unwrap().unwrap();
    let cursor = f.store.mailbox_cursor(child.id).unwrap();
    assert!(f.store.agent_wake_pending(child.id).unwrap());
    assert_eq!(refusal(&mut f, &waiting), Notified);
    f.reopen();
    assert_eq!(refusal(&mut f, &waiting), Held);
    assert_eq!(f.store.get_agent(child.id).unwrap(), waiting);
    assert_eq!(f.store.mailbox_cursor(child.id).unwrap(), cursor);
    assert!(f.store.agent_wake_pending(child.id).unwrap());
    let inbox = f.store.read_agent_inbox(root, 0, 10).unwrap();
    assert_eq!(inbox.len(), 1);
    let notice = &inbox[0].item.mail;
    assert_eq!((notice.from, notice.kind), (child.id, MailKind::Status));
    assert!(!notice.body.contains("private output"));
    let turn = f
        .store
        .claim_agent_turn(root, "fixture-qwen", 15)
        .unwrap()
        .unwrap();
    assert!(
        matches!(turn.trigger, AgentTurnTrigger::Mailbox { mail: Some(id), .. } if id == notice.id)
    );
    assert_eq!(f.store.agent_wait(root).unwrap(), Some(wait));

    // Acknowledging the notice cannot generate another. The child's own
    // wake is still good for one work claim once setup succeeds.
    let branch = f.branch;
    consume(
        &mut f,
        root,
        branch,
        turn.run.lease(),
        inbox[0].item.sequence,
    );
    run_state(&mut f, turn.run.lease(), RunState::Completed);
    f.store.settle_agent_turn(turn.run.id, 16).unwrap();
    assert_eq!(refusal(&mut f, &waiting), Held);
    assert!(!f.store.agent_wake_pending(root).unwrap());
    let resumed = f
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 17)
        .unwrap()
        .unwrap();
    assert!(resumed.answer.is_none());
    assert!(
        f.store
            .claim_agent_turn(child.id, "fixture-qwen", 18)
            .unwrap()
            .is_none()
    );
}

#[test]
fn an_interrupted_claim_stays_owned_and_only_its_own_dependency_is_notified() {
    let mut f = Fixture::new();
    let root = f.root;
    let other = f.spawn(root);
    let child = f.spawn(root);
    let turn = f
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 3)
        .unwrap()
        .unwrap();
    run_state(&mut f, turn.run.lease(), RunState::Interrupted);
    let running = f.store.get_agent(child.id).unwrap();
    assert_eq!(refusal(&mut f, &running), Held);
    wait_for_child(&mut f, child.id);
    f.operation(
        AgentActor::User,
        &send(root, other.id, MailKind::Question, None, "Ready?"),
    )
    .unwrap();
    assert_eq!(refusal(&mut f, &other), Held);
    assert_eq!(refusal(&mut f, &child), Held, "stale revision");
    assert_eq!(refusal(&mut f, &running), Notified);
    let recovered = f
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 17)
        .unwrap()
        .unwrap();
    assert_eq!(recovered.run.id, turn.run.id);
    assert_eq!(recovered.trigger, turn.trigger);
}

#[test]
fn no_status_wake_for_an_ordinary_wait_hidden_by_a_blocked_goal() {
    let mut f = Fixture::new();
    let root = f.root;
    let child = f.spawn(root);
    let goal = GoalId::new();
    let checkpoint = GoalCheckpoint {
        controller_revision: 1,
        status: GoalStatusKind::Blocked,
        wake_at: None,
        attempt: None,
        state: f
            .blobs
            .put(b"1".as_slice(), GOAL_STATE_MEDIA_TYPE, 1)
            .unwrap(),
    };
    f.store
        .execute_goal_operation(&f.blobs, CommandId::new(), &"create", 2, |tx| {
            tx.create_goal(goal, root, GoalSlot::Active, checkpoint)?;
            Ok(())
        })
        .unwrap();
    wait_for_child(&mut f, child.id);
    f.operation(
        AgentActor::User,
        &send(root, child.id, MailKind::Question, None, "Ready?"),
    )
    .unwrap();
    assert!(f.store.agent_wait(root).unwrap().is_none());
    assert_eq!(refusal(&mut f, &child), Held);
    assert!(!f.store.agent_wake_pending(root).unwrap());
    f.operation(AgentActor::Controller, &change(&child, AgentState::Failed))
        .unwrap();
    let closed = f.store.get_agent(child.id).unwrap();
    let answer = f
        .store
        .claim_agent_turn(root, "fixture-qwen", 15)
        .unwrap()
        .unwrap();
    assert!(answer.answer.is_some());
    let through = f.store.mailbox_cursor(root).unwrap().accepted;
    let branch = f.branch;
    consume(&mut f, root, branch, answer.run.lease(), through);
    run_state(&mut f, answer.run.lease(), RunState::Completed);
    f.store.settle_agent_turn(answer.run.id, 16).unwrap();

    let state = f
        .blobs
        .put(b"2".as_slice(), GOAL_STATE_MEDIA_TYPE, 1)
        .unwrap();
    let detail = f
        .blobs
        .put(b"{}".as_slice(), GOAL_EVENT_MEDIA_TYPE, 2)
        .unwrap();
    f.store
        .execute_goal_operation(&f.blobs, CommandId::new(), &"clear", 17, |tx| {
            tx.checkpoint_goal(
                goal,
                1,
                GoalCheckpoint {
                    controller_revision: 2,
                    status: GoalStatusKind::Cancelled,
                    wake_at: None,
                    attempt: None,
                    state,
                },
                detail,
            )?;
            Ok(())
        })
        .unwrap();
    f.reopen();
    assert_eq!(refusal(&mut f, &closed), Held);
    assert!(f.store.agent_wait(root).unwrap().is_none());
    assert!(
        f.store
            .claim_agent_turn(root, "fixture-qwen", 18)
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_resumed_assignment_reports_setup_failure_even_while_its_old_run_is_paused() {
    stopped_setup_notice(false);
}

#[test]
fn a_child_resuming_with_its_ancestor_reports_a_held_turn_only_after_resume() {
    stopped_setup_notice(true);
}

fn stopped_setup_notice(pause_parent: bool) {
    let mut f = Fixture::new();
    let root = f.root;
    let child = f.spawn(root);
    let turn = f
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 3)
        .unwrap()
        .unwrap();
    let running = f.store.get_agent(child.id).unwrap();
    f.operation(AgentActor::User, &change(&running, AgentState::Paused))
        .unwrap();
    run_state(&mut f, turn.run.lease(), RunState::Paused);
    let paused = f.store.get_agent(child.id).unwrap();
    let stopped = f.store.get_run(turn.run.id).unwrap();
    assert_eq!(paused.paused_by(), Some(PauseCause::User));
    assert_eq!(refusal(&mut f, &paused), Held);
    let branch = f.branch;
    let root_lease = pause_parent.then(|| {
        let lease = f.run(root, branch);
        f.store
            .execute(&CommandRequest::new(Command::RequestRunPause { lease }), 10)
            .unwrap();
        lease
    });
    f.operation(AgentActor::User, &change(&paused, AgentState::Pending))
        .unwrap();
    let pending = f.store.get_agent(child.id).unwrap();
    let status = if let Some(lease) = root_lease {
        assert_eq!(pending.paused_by(), Some(PauseCause::Ancestor));
        assert_eq!(refusal(&mut f, &pending), Held);
        run_state(&mut f, lease, RunState::Paused);
        let parent = f.store.get_run(lease.run_id).unwrap();
        f.store
            .execute(
                &CommandRequest::new(Command::ResumeRun {
                    run_id: parent.id,
                    expected_epoch: parent.epoch,
                }),
                11,
            )
            .unwrap();
        f.store.get_run(parent.id).unwrap()
    } else {
        assert_eq!(pending.state, AgentState::Pending);
        f.store
            .claim_agent_turn(root, "fixture-qwen", 12)
            .unwrap()
            .unwrap()
            .run
    };
    // Acknowledge the earlier status messages before registering a new wait.
    let accepted = f.store.mailbox_cursor(root).unwrap().accepted;
    consume(&mut f, root, branch, status.lease(), accepted);
    run_state(&mut f, status.lease(), RunState::Completed);
    if !pause_parent {
        f.store.settle_agent_turn(status.id, 13).unwrap();
    }
    assert!(!f.store.agent_wake_pending(root).unwrap());
    let wait = wait_for_child(&mut f, child.id);
    let cursor = f.store.mailbox_cursor(root).unwrap().accepted;
    assert_eq!(refusal(&mut f, &pending), Notified);
    assert_eq!(refusal(&mut f, &pending), Held);
    assert_eq!(f.store.mailbox_cursor(root).unwrap().accepted, cursor + 1);
    assert_eq!(f.store.agent_wait(root).unwrap(), Some(wait));
    assert_eq!(f.store.get_run(turn.run.id).unwrap(), stopped);
    let repaired = f
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 17)
        .unwrap()
        .unwrap();
    assert_eq!(repaired.run.id, turn.run.id);
    assert!(repaired.answer.is_none());
}
