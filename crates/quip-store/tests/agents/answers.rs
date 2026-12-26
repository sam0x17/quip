//! Pause causes, ancestor pauses, root holds and one-turn answer runs.

use super::*;
use quip_store::{AgentClaim, MailLimits, RunFence};

/// A running child, its claimed run and its executor's actor.
fn running(fixture: &mut Fixture) -> (AgentRecord, RunLease, AgentActor) {
    let child = fixture.spawn(fixture.root);
    let lease = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 3)
        .unwrap()
        .expect("the child's first turn")
        .run
        .lease();
    (
        fixture.store.get_agent(child.id).unwrap(),
        lease,
        AgentActor::Session {
            id: child.id,
            lease,
        },
    )
}

/// The cause the framing of answer run `run` states, read back the way the
/// terminal reads it.
fn framed(fixture: &Fixture, run: RunId) -> Option<AnswerCause> {
    let framing = fixture
        .store
        .answer_framing(run)
        .unwrap()
        .expect("a framing");
    AnswerCause::parse(&framing)
}

fn delivery(envelope: &AgentMailEnvelope) -> &MailDelivery {
    envelope.delivery.as_ref().expect("a decision")
}

fn follow_up(child: AgentId, mail: Option<AgentMail>) -> AgentRequest {
    AgentRequest {
        id: CommandId::new(),
        command: AgentCommand::FollowUp {
            id: child,
            mail: mail.map(Box::new),
        },
    }
}

fn redirect(from: SessionId, to: SessionId, body: &str) -> AgentMail {
    AgentMail {
        id: MailId::new(),
        from,
        to,
        reply_to: None,
        kind: MailKind::Redirect,
        body: body.into(),
        attachments: Vec::new(),
    }
}

/// The parent's executor, on a fresh root run.
fn parent(fixture: &mut Fixture) -> AgentActor {
    let (root, branch) = (fixture.root, fixture.branch);
    let lease = fixture.run(root, branch);
    AgentActor::Session { id: root, lease }
}

/// The child's run stops at the boundary its pause asked for.
fn stop_at_boundary(fixture: &mut Fixture, lease: RunLease) -> Run {
    let run = fixture.store.get_run(lease.run_id).unwrap();
    assert!(run.pause_requested, "the pause asked the run to stop");
    run_state(fixture, lease, RunState::Paused);
    fixture.store.get_run(lease.run_id).unwrap()
}

fn claim(fixture: &mut Fixture, session: SessionId, at: u64) -> Option<quip_store::AgentTurnClaim> {
    fixture
        .store
        .claim_agent_turn(session, "fixture-qwen", at)
        .unwrap()
}

/// A busy shared workspace admits only answer runs. A claim limited to them
/// leaves a work turn unclaimed and its agent unchanged for a later claim,
/// and takes an answer run as a full claim does.
#[test]
fn an_answers_only_claim_leaves_work_turns_for_later() {
    let mut fixture = Fixture::new();
    let child = fixture.spawn(fixture.root);
    let pending = fixture.store.get_agent(child.id).unwrap();
    let skipped = fixture
        .store
        .try_claim_answer_run(child.id, "fixture-qwen", PausedRootMail::Hold, 3)
        .unwrap();
    assert!(matches!(skipped, AgentClaim::Idle), "{skipped:?}");
    assert_eq!(fixture.store.get_agent(child.id).unwrap(), pending);
    assert!(fixture.store.active_run(child.id).unwrap().is_none());
    let work = claim(&mut fixture, child.id, 4).expect("the child's first turn");
    assert!(work.answer.is_none());
    run_state(&mut fixture, work.run.lease(), RunState::Completed);

    // A finished child answers mail in an answer run, which the limited
    // claim takes.
    let running = fixture.store.get_agent(child.id).unwrap();
    fixture
        .operation(
            AgentActor::Controller,
            &change(&running, AgentState::Complete),
        )
        .unwrap();
    fixture.store.settle_agent_turn(work.run.id, 5).unwrap();
    fixture
        .operation(
            AgentActor::User,
            &send(fixture.root, child.id, MailKind::Question, None, "Which?"),
        )
        .unwrap();
    let AgentClaim::Started(answer) = fixture
        .store
        .try_claim_answer_run(child.id, "fixture-qwen", PausedRootMail::Hold, 9)
        .unwrap()
    else {
        panic!("expected an answer run");
    };
    assert!(answer.answer.is_some());
    assert!(
        fixture.store.list_activity().unwrap().is_empty(),
        "an explicit answer doesn't reopen the finished assignment"
    );
}

/// Mail that would start a work turn while the session's shared directory is
/// busy starts a one-turn answer run in its place, which reads and sends mail
/// and changes no files: for an idle root, and for an agent waiting for its
/// answer. Each is owed the work turn that mail would have started, and
/// takes it once the directory is free; the agent keeps waiting until then.
#[test]
fn a_busy_directory_answers_mail_in_one_turn_and_owes_the_work_turn() {
    use quip_store::AgentTurnTrigger;
    let mut fixture = Fixture::new();
    fixture.store.set_mail_limits(MailLimits {
        spacing_ms: 0,
        ..MailLimits::default()
    });
    let (root, branch) = (fixture.root, fixture.branch);
    let (child, question) = child_awaiting_answer(&mut fixture);

    // The idle root reads the question in an answer run and answers it.
    let AgentClaim::Started(answering) = fixture
        .store
        .try_claim_answer_run(root, "fixture-qwen", PausedRootMail::Hold, 6)
        .unwrap()
    else {
        panic!("expected the root's answer run");
    };
    let record = answering.answer.clone().expect("an answer run");
    assert!(record.busy, "{record:?}");
    assert_eq!(record.resumed, None);
    assert_eq!(framed(&fixture, answering.run.id), Some(AnswerCause::Busy));
    let lease = answering.run.lease();
    consume(&mut fixture, root, branch, lease, question.item.sequence);
    let answer = accepted(
        fixture
            .operation(
                AgentActor::Session { id: root, lease },
                &send(
                    root,
                    child.id,
                    MailKind::Answer,
                    Some(question.item.mail.id),
                    "Keep it.",
                ),
            )
            .unwrap(),
    );
    let InputAdvance::Finished(ended) = fixture.store.advance_input(lease, true, 7).unwrap() else {
        panic!("expected the root's answer run to end");
    };
    assert_eq!(ended.state, RunState::Completed);
    fixture.store.settle_agent_turn(ended.id, 7).unwrap();

    // The waiting child reads the answer in its own answer run; its state
    // stays as it was until the run ends.
    let AgentClaim::Started(answering) = fixture
        .store
        .try_claim_answer_run(child.id, "fixture-qwen", PausedRootMail::Hold, 8)
        .unwrap()
    else {
        panic!("expected the child's answer run");
    };
    assert!(answering.answer.as_ref().is_some_and(|record| record.busy));
    assert_eq!(framed(&fixture, answering.run.id), Some(AnswerCause::Busy));
    let waiting = fixture.store.get_agent(child.id).unwrap();
    assert_eq!(
        (waiting.state, waiting.reason.as_deref()),
        (AgentState::Waiting, Some("awaiting answer"))
    );
    let lease = answering.run.lease();
    consume(
        &mut fixture,
        child.id,
        child.branch_id,
        lease,
        answer.item.sequence,
    );
    let InputAdvance::Finished(ended) = fixture.store.advance_input(lease, true, 9).unwrap() else {
        panic!("expected the child's answer run to end");
    };
    fixture.store.settle_agent_turn(ended.id, 9).unwrap();

    // It is owed the turn the answer would have started: not while the
    // directory is busy, but as soon as it is free. It waits as it did.
    let owed = fixture.store.get_agent(child.id).unwrap();
    assert_eq!(owed, waiting);
    assert!(candidates(&fixture).contains(&child.id));
    let busy = fixture
        .store
        .try_claim_answer_run(child.id, "fixture-qwen", PausedRootMail::Hold, 10)
        .unwrap();
    assert!(matches!(busy, AgentClaim::Idle), "{busy:?}");
    let work = claim(&mut fixture, child.id, 11).expect("the child's work turn");
    assert_eq!(work.answer, None);
    assert_eq!(work.trigger, AgentTurnTrigger::DirectoryFree);
    assert_eq!(
        fixture.store.get_agent(child.id).unwrap().state,
        AgentState::Running
    );
    assert!(!candidates(&fixture).contains(&child.id));

    // So is the root, whose turn starts once the directory is free, once.
    assert!(candidates(&fixture).contains(&root));
    let work = claim(&mut fixture, root, 12).expect("the root's work turn");
    assert_eq!(work.answer, None);
    assert_eq!(work.trigger, AgentTurnTrigger::DirectoryFree);
    run_state(&mut fixture, work.run.lease(), RunState::Completed);
    fixture.store.settle_agent_turn(work.run.id, 13).unwrap();
    assert!(!candidates(&fixture).contains(&root));
    assert!(claim(&mut fixture, root, 14).is_none());
}

/// A busy directory turns only mail into an answer run. A root whose stopped
/// run holds its mail for the user keeps holding it.
#[test]
fn a_busy_directory_keeps_a_stopped_roots_mail_held() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, _, actor) = running(&mut fixture);
    let root_lease = fixture.run(root, fixture.branch);
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::RequestRunPause { lease: root_lease }),
            4,
        )
        .unwrap();
    run_state(&mut fixture, root_lease, RunState::Paused);
    fixture
        .operation(
            actor,
            &send(child.id, root, MailKind::Update, None, "News."),
        )
        .unwrap();
    let held = fixture
        .store
        .try_claim_answer_run(root, "fixture-qwen", PausedRootMail::Hold, 6)
        .unwrap();
    assert!(matches!(held, AgentClaim::Idle), "{held:?}");
    assert_eq!(
        fixture.store.active_run(root).unwrap().map(|run| run.state),
        Some(RunState::Paused)
    );
}

#[test]
fn paused_root_accepts_child_mail_and_holds_it() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, child_lease, actor) = running(&mut fixture);
    let root_lease = fixture.run(root, fixture.branch);
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::RequestRunPause { lease: root_lease }),
            8,
        )
        .unwrap();
    // The child may still send; the root holds the mail visibly.
    let question = accepted(
        fixture
            .operation(
                actor,
                &send(child.id, root, MailKind::Question, None, "During pause?"),
            )
            .unwrap(),
    );
    assert_eq!(
        delivery(&question).decision,
        DeliveryDecision::Held {
            reason: HoldReason::UserPaused
        }
    );
    // Tools stay fenced, and the scheduler pauses the child at its boundary.
    let prepared = fixture.store.execute(
        &CommandRequest::new(Command::PrepareTool {
            lease: child_lease,
            id: ToolInvocationId::new(),
            call_id: "fenced".into(),
            name: "ls".into(),
            arguments: serde_json::json!({}),
            effect: EffectKind::ReadOnly,
        }),
        8,
    );
    assert!(matches!(prepared, Err(StoreError::Busy(_))), "{prepared:?}");
    assert_eq!(
        fixture.store.run_fence(child_lease.run_id).unwrap(),
        RunFence::Boundary(PauseCause::Ancestor)
    );
    run_state(&mut fixture, root_lease, RunState::Paused);
    assert!(fixture.store.agent_wake_pending(root).unwrap());
    assert!(claim(&mut fixture, root, 9).is_none(), "held by default");
    // With one-turn answers on, the paused root answers without resuming.
    let AgentClaim::Started(answer) = fixture
        .store
        .try_claim_agent_turn_with(root, "fixture-qwen", PausedRootMail::OneTurn, 10)
        .unwrap()
    else {
        panic!("expected an answer run");
    };
    let record = answer.answer.expect("an answer run");
    assert_eq!(record.chain, 1);
    assert_eq!(record.resumed.unwrap().state, RunState::Paused);
    assert_eq!(answer.run.id, root_lease.run_id);
}

#[test]
fn a_pause_releases_the_slot_at_the_boundary_and_follow_up_must_reclaim_it() {
    let mut f = Fixture::new();
    f.policy.root_fan_out = Some(NonZeroU16::MIN);
    let root = f.root;
    let (child, lease, _) = running(&mut f);
    let parent = parent(&mut f);
    f.operation(parent, &change(&child, AgentState::Paused))
        .unwrap();
    assert_eq!(f.room(root), 0);
    stop_at_boundary(&mut f, lease);
    assert_eq!(f.room(root), 1);
    let paused = f.store.get_agent(child.id).unwrap();
    let next = f.spawn(root);
    let objective = redirect(root, child.id, "Check the other fixture.");
    let request = follow_up(child.id, Some(objective));
    let head = f.store.session_head(child.id).unwrap();
    assert!(matches!(
        f.operation(parent, &request),
        Err(StoreError::Busy(reason)) if reason.contains("limit 1")
    ));
    assert_eq!(f.store.session_head(child.id).unwrap(), head);
    assert_eq!(f.store.get_agent(child.id).unwrap(), paused);
    f.operation(AgentActor::User, &change(&next, AgentState::Cancelled))
        .unwrap();
    f.operation(parent, &request).unwrap();
    assert_eq!(f.room(root), 0);
}

#[test]
fn a_paused_agent_can_answer_at_capacity_without_resuming_its_assignment() {
    let mut f = Fixture::new();
    f.policy.root_fan_out = Some(NonZeroU16::MIN);
    let root = f.root;
    let (child, lease, _) = running(&mut f);
    f.operation(AgentActor::User, &change(&child, AgentState::Paused))
        .unwrap();
    stop_at_boundary(&mut f, lease);
    f.store.settle_agent_turn(lease.run_id, 9).unwrap();
    let replacement = f.spawn(root);
    accepted(
        f.operation(
            AgentActor::User,
            &send(root, child.id, MailKind::Question, None, "Which file?"),
        )
        .unwrap(),
    );
    let answer = |f: &mut Fixture, at| {
        let AgentClaim::Started(turn) = f
            .store
            .try_claim_scheduled_turn_with_policy(child.id, &f.policy, false, at)
            .unwrap()
        else {
            panic!("expected an answer")
        };
        assert!(turn.answer.is_some());
        assert_eq!(f.room(root), 0);
        turn.run
    };
    let first = answer(&mut f, 10);
    run_state(&mut f, first.lease(), RunState::Interrupted);
    let recovered = answer(&mut f, 12);
    assert_eq!(first.id, recovered.id);
    let paused = f.store.get_agent(child.id).unwrap();
    assert_eq!(paused.state, AgentState::Paused);
    assert!(matches!(
        f.operation(AgentActor::User, &change(&paused, AgentState::Pending)),
        Err(StoreError::Busy(reason)) if reason.contains("limit 1")
    ));
    f.store
        .execute(
            &CommandRequest::new(Command::EndAnswerRun {
                lease: recovered.lease(),
            }),
            13,
        )
        .unwrap();
    f.store.settle_agent_turn(recovered.id, 14).unwrap();
    assert_eq!(
        f.store.get_agent(child.id).unwrap().state,
        AgentState::Paused
    );
    assert_eq!(f.store.get_agent(replacement.id).unwrap(), replacement);
    assert_eq!(f.room(root), 0);
}

#[test]
fn resuming_an_ancestor_holds_descendants_until_the_tree_has_room() {
    let mut f = Fixture::new();
    let root = f.root;
    f.policy.root_descendants = NonZeroU16::new(2).unwrap();
    let child = f.spawn(root);
    let grandchild = f.spawn(child.id);
    for agent in [&child, &grandchild] {
        f.operation(AgentActor::User, &change(agent, AgentState::Paused))
            .unwrap();
    }
    let replacement = f.spawn(root);
    for id in [grandchild.id, child.id] {
        let paused = f.store.get_agent(id).unwrap();
        f.operation(AgentActor::User, &change(&paused, AgentState::Pending))
            .unwrap();
    }
    let paused = f.store.get_agent(grandchild.id).unwrap();
    assert_eq!(paused.paused_by(), Some(PauseCause::Ancestor));
    let claim = |f: &mut Fixture| {
        f.store
            .try_claim_scheduled_turn_with_policy(grandchild.id, &f.policy, false, 8)
            .unwrap()
    };
    assert_eq!(claim(&mut f), AgentClaim::Idle);
    assert_eq!(f.store.get_agent(grandchild.id).unwrap(), paused);
    f.operation(
        AgentActor::User,
        &change(&replacement, AgentState::Cancelled),
    )
    .unwrap();
    assert!(matches!(claim(&mut f), AgentClaim::Started(_)));
    assert_eq!(f.room(root), 0);
}

#[test]
fn parent_follow_up_resumes_a_child_it_interrupted() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, child_lease, _) = running(&mut fixture);
    let parent = parent(&mut fixture);
    fixture
        .operation(parent, &change(&child, AgentState::Paused))
        .unwrap();
    let paused = fixture.store.get_agent(child.id).unwrap();
    assert_eq!(paused.paused_by(), Some(PauseCause::Parent));
    // The interrupt is a boundary pause, not an abort.
    let run = stop_at_boundary(&mut fixture, child_lease);
    assert_eq!(run.pause_reason.as_deref(), Some("parent"));

    let resumed = fixture
        .operation(parent, &follow_up(child.id, None))
        .unwrap();
    let AgentCommandResult::Agent(resumed) = resumed.outcome.result else {
        panic!("expected the resumed agent");
    };
    assert_eq!(resumed.state, AgentState::Pending);
    assert_eq!(resumed.pause_cause, None);
    let work = claim(&mut fixture, child.id, 9).expect("the child resumes its work");
    assert_eq!(work.answer, None);
    assert_eq!(work.run.id, child_lease.run_id);

    // Paused again, a follow-up with an objective resumes it and sends the
    // objective as redirect mail.
    let running = fixture.store.get_agent(child.id).unwrap();
    fixture
        .operation(parent, &change(&running, AgentState::Paused))
        .unwrap();
    stop_at_boundary(&mut fixture, work.run.lease());
    let objective = redirect(root, child.id, "Check the other fixture.");
    let sent = accepted(
        fixture
            .operation(parent, &follow_up(child.id, Some(objective.clone())))
            .unwrap(),
    );
    assert_eq!(sent.item.mail, objective);
    assert_eq!(
        fixture.store.get_agent(child.id).unwrap().state,
        AgentState::Pending
    );
    // A user pause is the user's to lift.
    let pending = fixture.store.get_agent(child.id).unwrap();
    fixture
        .operation(AgentActor::User, &change(&pending, AgentState::Paused))
        .unwrap();
    let error = fixture
        .operation(parent, &follow_up(child.id, None))
        .unwrap_err();
    assert!(
        matches!(&error, StoreError::Conflict(text) if text.contains("was paused by the user")),
        "{error:?}"
    );
}

#[test]
fn redirect_to_a_paused_child_starts_an_answer_run_without_resuming() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, child_lease, _) = running(&mut fixture);
    let parent = parent(&mut fixture);
    fixture
        .operation(parent, &change(&child, AgentState::Paused))
        .unwrap();
    stop_at_boundary(&mut fixture, child_lease);
    let sent = accepted(
        fixture
            .operation(
                parent,
                &send(root, child.id, MailKind::Redirect, None, "new direction"),
            )
            .unwrap(),
    );
    assert_eq!(delivery(&sent).decision, DeliveryDecision::Wake);
    assert_eq!(
        delivery(&sent).text,
        "Sent. Research child is paused and answers in one turn."
    );
    let paused = fixture.store.get_agent(child.id).unwrap();
    assert_eq!(paused.state, AgentState::Paused);
    // A parent resumes with agent_follow_up, not a state change.
    let error = fixture
        .operation(parent, &change(&paused, AgentState::Pending))
        .unwrap_err();
    assert!(matches!(error, StoreError::Invalid(_)), "{error:?}");
    let answer = claim(&mut fixture, child.id, 9).expect("an answer run");
    let record = answer.answer.expect("an answer run");
    let ret = record.resumed.expect("it resumed the paused run");
    assert_eq!(ret.state, RunState::Paused);
    assert_eq!(ret.pause_reason.as_deref(), Some("parent"));
    assert_eq!(answer.run.id, child_lease.run_id);
    assert_eq!(answer.run.state, RunState::Running);
    let view = fixture.policy.mail_view();
    let summary = fixture.store.mailbox_summary(root, view, 9).unwrap();
    let [row] = summary.active_agents.as_slice() else {
        panic!("a paused child is answering");
    };
    assert_eq!(row.agent_id, child.id);
    assert_eq!(row.run_id, Some(child_lease.run_id));
    assert_eq!(row.state, AgentState::Running);
    assert_eq!(row.started_at_ms, 9);
    // The terminal labels the run from the cause its framing states.
    assert_eq!(
        framed(&fixture, answer.run.id),
        Some(AnswerCause::Paused {
            why: "paused by your parent".into()
        })
    );
    assert_eq!(
        fixture.store.get_agent(child.id).unwrap().state,
        AgentState::Paused
    );
    assert_eq!(
        fixture
            .store
            .run_origin(answer.run.id)
            .unwrap()
            .unwrap()
            .kind,
        AgentTurnKind::Answer
    );
}

/// The reason a parent gives for its pause stays on the child's record, and
/// the child reads it when it answers mail; the default reason of a pause
/// without one adds nothing there.
#[test]
fn a_parents_reason_for_its_pause_opens_the_childs_answer_run() {
    const WHY: &str = "The schema is \"changing\"; wait.";
    for (reason, note) in [
        (
            WHY,
            Some(
                r#"Your parent gave this reason for the pause (JSON string): "The schema is \"changing\"; wait.". Do not continue"#,
            ),
        ),
        (REQUESTED_PAUSE_REASON, None),
    ] {
        let mut fixture = Fixture::new();
        let root = fixture.root;
        let (child, child_lease, _) = running(&mut fixture);
        let parent = parent(&mut fixture);
        let mut pause = change(&child, AgentState::Paused);
        let AgentCommand::Update { reason: given, .. } = &mut pause.command else {
            unreachable!();
        };
        *given = Some(reason.into());
        fixture.operation(parent, &pause).unwrap();
        stop_at_boundary(&mut fixture, child_lease);
        let paused = fixture.store.get_agent(child.id).unwrap();
        assert_eq!(paused.reason.as_deref(), Some(reason));
        assert_eq!(paused.paused_by(), Some(PauseCause::Parent));
        fixture
            .operation(
                parent,
                &send(root, child.id, MailKind::Question, None, "Which file?"),
            )
            .unwrap();
        let answer = claim(&mut fixture, child.id, 9).expect("an answer run");
        let framing = fixture
            .store
            .answer_framing(answer.run.id)
            .unwrap()
            .unwrap();
        assert!(
            framing.starts_with(
                "You are paused by your parent. Quip woke you for one turn to read and answer the mail below. "
            ),
            "{framing}"
        );
        match note {
            Some(note) => assert!(framing.contains(note), "{framing}"),
            None => assert!(!framing.contains("reason"), "{framing}"),
        }
        assert_eq!(
            framed(&fixture, answer.run.id),
            Some(AnswerCause::Paused {
                why: "paused by your parent".into()
            })
        );
    }
}

#[test]
fn failed_agents_can_be_cleared_without_discarding_stopped_runs() {
    for state in [RunState::Blocked, RunState::Interrupted] {
        let mut f = Fixture::new();
        let root = f.root;
        let (child, lease, _) = running(&mut f);
        run_state(&mut f, lease, state);
        f.operation(AgentActor::Controller, &change(&child, AgentState::Failed))
            .unwrap();
        f.store.settle_agent_turn(lease.run_id, 10).unwrap();
        let failed = f.store.get_agent(child.id).unwrap();
        let markers = f.store.clearable_agents(root).unwrap();
        assert_eq!(markers, [(failed.id, failed.revision)]);
        assert!(
            f.store
                .listed_agents(root, None, 1, &markers)
                .unwrap()
                .is_empty()
        );
        assert_eq!(f.store.get_run(lease.run_id).unwrap().state, state);
        assert_eq!(f.store.list_agents(root, None, 1).unwrap(), [failed]);
    }
}

#[test]
fn question_to_a_finished_child_starts_an_answer_run() {
    for state in [AgentState::Complete, AgentState::Failed] {
        check_finished_answer(state);
    }
}

fn check_finished_answer(state: AgentState) {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, child_lease, _) = running(&mut fixture);
    run_state(&mut fixture, child_lease, RunState::Completed);
    fixture
        .operation(AgentActor::Controller, &change(&child, state))
        .unwrap();
    fixture
        .store
        .settle_agent_turn(child_lease.run_id, 4)
        .unwrap();
    let finished = fixture.store.get_agent(child.id).unwrap();
    let cleared = fixture.store.clearable_agents(root).unwrap();
    assert_eq!(cleared, [(finished.id, finished.revision)]);
    let sent = accepted(
        fixture
            .operation(
                AgentActor::User,
                &send(root, child.id, MailKind::Question, None, "Still there?"),
            )
            .unwrap(),
    );
    assert_eq!(
        delivery(&sent).text,
        "Sent. Research child finished; it answers in one turn and its result stays as recorded."
    );
    let answer = claim(&mut fixture, child.id, 9).expect("an answer run");
    let record = answer.answer.expect("an answer run");
    assert_eq!(record.resumed, None);
    assert_ne!(answer.run.id, child_lease.run_id);
    assert_eq!(
        framed(&fixture, answer.run.id),
        Some(AnswerCause::Finished {
            failed: state == AgentState::Failed
        })
    );
    assert_eq!(
        fixture.store.get_agent(child.id).unwrap(),
        finished,
        "the claim leaves the agent as it was"
    );
    assert!(fixture.store.clearable_agents(root).unwrap().is_empty());
    assert_eq!(
        fixture
            .store
            .listed_agents(root, None, 1, &cleared)
            .unwrap(),
        std::slice::from_ref(&finished)
    );
    let view = fixture.policy.mail_view();
    let summary = fixture.store.mailbox_summary(root, view, 9).unwrap();
    assert!(
        summary.active_agents.is_empty(),
        "the assignment remains closed"
    );
    let receipt = fixture
        .store
        .execute(
            &CommandRequest::new(Command::EndAnswerRun {
                lease: answer.run.lease(),
            }),
            10,
        )
        .unwrap();
    let CommandResult::Run(ended) = receipt.result else {
        panic!("expected the ended run");
    };
    assert_eq!(ended.state, RunState::Completed);
    fixture.store.settle_agent_turn(ended.id, 10).unwrap();
    assert_eq!(fixture.store.get_agent(child.id).unwrap(), finished);
    assert!(
        fixture
            .store
            .listed_agents(root, None, 1, &cleared)
            .unwrap()
            .is_empty()
    );
    assert!(
        fixture
            .store
            .mailbox_summary(root, view, 10)
            .unwrap()
            .active_agents
            .is_empty()
    );
}

/// Simulate a previous daemon's response to ordinary mail by admitting
/// the claim as a paused child. Keep the real terminal event and mail.
fn legacy_update_answer(state: AgentState) -> (Fixture, AgentRecord, Run) {
    let mut f = Fixture::new();
    let (child, lease, _) = running(&mut f);
    run_state(&mut f, lease, RunState::Completed);
    f.operation(AgentActor::Controller, &change(&child, state))
        .unwrap();
    f.store.settle_agent_turn(lease.run_id, 4).unwrap();
    let child = f.store.get_agent(child.id).unwrap();
    let db = rusqlite::Connection::open(&f.path).unwrap();
    let sql = "UPDATE agents SET state=?1, record=json_set(record, '$.state', ?1) WHERE id=?2";
    let simulate_state = |state: &str| {
        let changed = db
            .execute(sql, rusqlite::params![state, child.id.to_string()])
            .unwrap();
        assert_eq!(changed, 1);
    };
    simulate_state("paused");
    let sender = parent(&mut f);
    let update = send(f.root, child.id, MailKind::Update, None, "Thanks.");
    f.operation(sender, &update).unwrap();
    let answer = claim(&mut f, child.id, 10).unwrap();
    assert!(answer.answer.is_some());
    simulate_state(if state == AgentState::Failed {
        "failed"
    } else {
        "complete"
    });
    assert_eq!(f.store.get_agent(child.id).unwrap(), child);
    (f, child, answer.run)
}

#[test]
fn restart_retires_an_obsolete_update_answer_without_losing_the_note() {
    for state in [AgentState::Complete, AgentState::Failed] {
        check_obsolete_update(state);
    }
}

fn check_obsolete_update(state: AgentState) {
    for staged in [false, true] {
        let (mut f, child, run) = legacy_update_answer(state);
        if staged {
            comms::stage(&mut f, child.id, child.branch_id, run.lease());
            run_state(&mut f, run.lease(), RunState::Interrupted);
        }
        let before = f.store.mailbox_cursor(child.id).unwrap();
        f.reopen();
        f.store.recover_interrupted(12).unwrap();
        f.reopen();
        assert!(f.store.recover_interrupted(13).unwrap().is_empty());
        assert_eq!(f.store.get_run(run.id).unwrap().state, RunState::Cancelled);
        assert!(f.store.answer_run(run.id).unwrap().is_none());
        assert!(!candidates(&f).contains(&child.id));
        assert!(claim(&mut f, child.id, 14).is_none());
        assert_eq!(f.store.get_agent(child.id).unwrap(), child);
        assert_eq!(f.store.mailbox_cursor(child.id).unwrap(), before);
        let note = f.store.read_agent_inbox(child.id, 0, 1).unwrap();
        assert_eq!(note[0].item.mail.body, "Thanks.");

        let question = send(f.root, child.id, MailKind::Question, None, "Which file?");
        f.operation(AgentActor::User, &question).unwrap();
        let fresh = claim(&mut f, child.id, 15).expect("explicit question");
        assert_ne!(fresh.run.id, run.id);
        f.reopen();
        f.store.recover_interrupted(16).unwrap();
        let resumed = claim(&mut f, child.id, 17).expect("recover the question");
        assert_eq!(resumed.run.id, fresh.run.id);
        assert!(resumed.answer.is_some());
    }
}

#[test]
fn restart_preserves_a_partial_answer_or_a_later_question_or_unknown_effect() {
    for case in ["partial", "question", "unknown"] {
        let (mut f, child, run) = legacy_update_answer(AgentState::Complete);
        match case {
            "partial" => {
                comms::stage(&mut f, child.id, child.branch_id, run.lease());
                let branch = f.store.get_branch(child.branch_id).unwrap();
                f.store
                    .execute(
                        &CommandRequest::new(Command::AppendNode {
                            session_id: child.id,
                            branch_id: child.branch_id,
                            expected_revision: branch.context_revision,
                            id: NodeId::new(),
                            payload: NodePayload::InterruptedAssistant {
                                run_id: run.id,
                                content: vec![ContentBlock::text("I found")],
                                model: None,
                                usage: None,
                                reason: "interrupted".into(),
                                partial_response: serde_json::Value::Null,
                                failure: None,
                            },
                            lease: Some(run.lease()),
                            consume_mail: None,
                        }),
                        11,
                    )
                    .unwrap();
            }
            "question" => {
                let question = send(f.root, child.id, MailKind::Question, None, "Which file?");
                f.operation(AgentActor::User, &question).unwrap();
            }
            _ => {
                tool_call(
                    &mut f,
                    run.lease(),
                    "write",
                    serde_json::json!({}),
                    EffectKind::Mutating,
                );
            }
        }
        f.reopen();
        f.store.recover_interrupted(12).unwrap();
        assert!(f.store.answer_run(run.id).unwrap().is_some());
        if case == "unknown" {
            assert!(f.store.session_has_unknown_tool_effects(child.id).unwrap());
            assert_eq!(f.store.get_run(run.id).unwrap().state, RunState::Blocked);
        } else {
            let resumed = claim(&mut f, child.id, 13).expect(case);
            assert_eq!(resumed.run.id, run.id);
            assert!(resumed.answer.is_some());
        }
    }
}

#[test]
fn blocked_root_does_not_fence_descendants() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, child_lease, actor) = running(&mut fixture);
    let root_lease = fixture.run(root, fixture.branch);
    run_state(&mut fixture, root_lease, RunState::Blocked);
    assert_eq!(
        fixture.store.run_fence(child_lease.run_id).unwrap(),
        RunFence::None
    );
    let sent = accepted(
        fixture
            .operation(
                actor,
                &send(child.id, root, MailKind::Question, None, "Blocked?"),
            )
            .unwrap(),
    );
    assert!(matches!(
        delivery(&sent).decision,
        DeliveryDecision::Held {
            reason: HoldReason::Blocked { .. }
        }
    ));
    tool_call(
        &mut fixture,
        child_lease,
        "ls",
        serde_json::json!({}),
        EffectKind::ReadOnly,
    );
    // An interrupted root does not fence its descendants either.
    let blocked = fixture.store.get_run(root_lease.run_id).unwrap();
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::SetRunState {
                lease: blocked.lease(),
                state: RunState::Interrupted,
                reason: None,
            }),
            9,
        )
        .unwrap();
    assert_eq!(
        fixture.store.run_fence(child_lease.run_id).unwrap(),
        RunFence::None
    );
}

#[test]
fn pause_cause_precedence() {
    assert_eq!(PauseCause::Parent.max(PauseCause::User), PauseCause::User);
    assert_eq!(PauseCause::User.max(PauseCause::Parent), PauseCause::User);
    assert_eq!(
        PauseCause::System.max(PauseCause::Parent),
        PauseCause::Parent
    );
    assert_eq!(
        PauseCause::Ancestor.max(PauseCause::System),
        PauseCause::System
    );

    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, child_lease, _) = running(&mut fixture);
    let parent = parent(&mut fixture);
    let cause = |fixture: &Fixture| fixture.store.get_agent(child.id).unwrap().paused_by();
    fixture
        .operation(parent, &change(&child, AgentState::Paused))
        .unwrap();
    assert_eq!(cause(&fixture), Some(PauseCause::Parent));
    // The user's pause raises the cause; a parent's pause never lowers it.
    let paused = fixture.store.get_agent(child.id).unwrap();
    fixture
        .operation(AgentActor::User, &change(&paused, AgentState::Paused))
        .unwrap();
    assert_eq!(cause(&fixture), Some(PauseCause::User));
    let paused = fixture.store.get_agent(child.id).unwrap();
    let error = fixture
        .operation(parent, &change(&paused, AgentState::Paused))
        .unwrap_err();
    assert!(matches!(error, StoreError::Conflict(_)), "{error:?}");
    assert_eq!(cause(&fixture), Some(PauseCause::User));
    let run = stop_at_boundary(&mut fixture, child_lease);
    assert_eq!(run.pause_reason.as_deref(), Some("user"));

    // A user resume while the root is paused leaves only the root's pause.
    let AgentActor::Session {
        lease: root_lease, ..
    } = parent
    else {
        unreachable!("the parent is a session")
    };
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::RequestRunPause { lease: root_lease }),
            9,
        )
        .unwrap();
    let paused = fixture.store.get_agent(child.id).unwrap();
    fixture
        .operation(AgentActor::User, &change(&paused, AgentState::Pending))
        .unwrap();
    assert_eq!(cause(&fixture), Some(PauseCause::Ancestor));
    assert!(claim(&mut fixture, child.id, 10).is_none());
    // When the root resumes, the child resumes with it.
    run_state(&mut fixture, root_lease, RunState::Paused);
    let paused_root = fixture.store.get_run(root_lease.run_id).unwrap();
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::ResumeRun {
                run_id: paused_root.id,
                expected_epoch: paused_root.epoch,
            }),
            11,
        )
        .unwrap();
    assert!(
        fixture
            .store
            .agent_candidates(None, 32)
            .unwrap()
            .contains(&child.id)
    );
    let work = claim(&mut fixture, child.id, 12).expect("the child resumes");
    assert_eq!(work.answer, None);
    assert_eq!(
        fixture.store.get_agent(child.id).unwrap().state,
        AgentState::Running
    );
    assert_eq!(fixture.store.get_agent(root).ok(), None);
}

#[test]
fn answer_claim_resumes_a_paused_run_and_records_its_return() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, child_lease, _) = running(&mut fixture);
    fixture
        .operation(AgentActor::User, &change(&child, AgentState::Paused))
        .unwrap();
    let paused_run = stop_at_boundary(&mut fixture, child_lease);
    fixture
        .operation(
            AgentActor::User,
            &send(root, child.id, MailKind::Question, None, "Where are you?"),
        )
        .unwrap();
    let answer = claim(&mut fixture, child.id, 9).expect("an answer run");
    assert_eq!(
        answer.answer.as_ref().unwrap().resumed,
        Some(RunReturn {
            state: RunState::Paused,
            reason: paused_run.reason.clone(),
            pause_reason: Some("user".into()),
            pause_requested: true,
            final_response: paused_run.final_response,
            model_retry: None,
        })
    );
    assert_eq!(answer.run.epoch, paused_run.epoch + 1);
    assert!(!answer.run.pause_requested);
    assert_eq!(
        fixture.store.answer_run(answer.run.id).unwrap(),
        answer.answer
    );
    // It may execute tools though the agent is paused.
    tool_call(
        &mut fixture,
        answer.run.lease(),
        "read",
        serde_json::json!({"path": "a"}),
        EffectKind::ReadOnly,
    );
    let receipt = fixture.store.execute(
        &CommandRequest::new(Command::EndAnswerRun {
            lease: answer.run.lease(),
        }),
        10,
    );
    // A started tool must settle first: ending fences it.
    let CommandResult::Run(ended) = receipt.unwrap().result else {
        panic!("expected the restored run");
    };
    assert_eq!(ended.state, RunState::Paused);
    assert!(ended.pause_requested);
    assert_eq!(ended.pause_reason.as_deref(), Some("user"));
    fixture.store.settle_agent_turn(ended.id, 10).unwrap();
    let agent = fixture.store.get_agent(child.id).unwrap();
    assert_eq!(agent.paused_by(), Some(PauseCause::User));
    assert_eq!(fixture.store.answer_run(ended.id).unwrap(), None);
}

/// An answer run's requests retry on a budget of their own: the stopped
/// work run's retry record does not count against them, and the work run
/// gets that record back when the answer run ends.
#[test]
fn an_answer_run_retries_on_its_own_budget_and_restores_the_work_runs_record() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, child_lease, _) = running(&mut fixture);
    let retry = |fixture: &mut Fixture, lease: RunLease, update: ModelRetryUpdate| {
        let CommandResult::Run(run) = fixture
            .store
            .execute(
                &CommandRequest::new(Command::RecordModelRetry { lease, update }),
                4,
            )
            .unwrap()
            .result
        else {
            panic!("expected the run");
        };
        run
    };
    let schedule = ModelRetryUpdate::Schedule {
        attempt: 1,
        max_attempts: 2,
        delay_ms: 2_000,
        cause: TransientCause::ServerError,
        error: "busy".into(),
    };
    // The child's request failed transiently, and the user pauses it during
    // the backoff.
    retry(&mut fixture, child_lease, schedule.clone());
    fixture
        .operation(AgentActor::User, &change(&child, AgentState::Paused))
        .unwrap();
    let paused_run = stop_at_boundary(&mut fixture, child_lease);
    let work_record = paused_run.model_retry.clone().expect("a retry record");
    assert_eq!(work_record.status, ModelRetryStatus::Cancelled);
    fixture
        .operation(
            AgentActor::User,
            &send(root, child.id, MailKind::Question, None, "Where are you?"),
        )
        .unwrap();
    let answer = claim(&mut fixture, child.id, 9).expect("an answer run");
    assert_eq!(answer.run.model_retry, None);
    assert_eq!(
        answer
            .answer
            .as_ref()
            .unwrap()
            .resumed
            .as_ref()
            .unwrap()
            .model_retry,
        Some(work_record.clone())
    );
    // The answer run's own request fails and retries from its first attempt.
    let lease = answer.run.lease();
    let scheduled = retry(&mut fixture, lease, schedule);
    assert_eq!(scheduled.model_retry.as_ref().unwrap().attempt, 1);
    let begun = retry(&mut fixture, lease, ModelRetryUpdate::Begin);
    assert_eq!(begun.state, RunState::Running);
    let CommandResult::Run(ended) = fixture
        .store
        .execute(&CommandRequest::new(Command::EndAnswerRun { lease }), 10)
        .unwrap()
        .result
    else {
        panic!("expected the restored run");
    };
    assert_eq!(ended.state, RunState::Paused);
    assert_eq!(ended.model_retry, Some(work_record));
}

#[test]
fn settle_unrun_call_is_idempotent() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, child_lease, _) = running(&mut fixture);
    // The child's response asks for a call that never starts.
    let call_id = "call_unrun".to_owned();
    let arguments = serde_json::json!({"path": "b"});
    let revision = fixture
        .store
        .get_branch(child.branch_id)
        .unwrap()
        .context_revision;
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::AppendNode {
                session_id: child.id,
                branch_id: child.branch_id,
                expected_revision: revision,
                id: NodeId::new(),
                payload: NodePayload::Message(Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::tool_call(
                        call_id.clone(),
                        "read",
                        arguments.clone(),
                    )],
                    tool_call_id: None,
                    model: None,
                    usage: None,
                }),
                lease: Some(child_lease),
                consume_mail: None,
            }),
            8,
        )
        .unwrap();
    let settle = |fixture: &mut Fixture, lease: RunLease| {
        let revision = fixture
            .store
            .get_branch(child.branch_id)
            .unwrap()
            .context_revision;
        CommandRequest::new(Command::SettleUnrunCall {
            lease,
            call_id: call_id.clone(),
            name: "read".into(),
            arguments: arguments.clone(),
            disposition: UnrunCall::Skipped,
            expected_revision: revision,
            node_id: NodeId::new(),
        })
    };
    // Only an answer run settles calls it does not run.
    let request = settle(&mut fixture, child_lease);
    assert!(matches!(
        fixture.store.execute(&request, 8),
        Err(StoreError::Conflict(_))
    ));
    fixture
        .operation(AgentActor::User, &change(&child, AgentState::Paused))
        .unwrap();
    stop_at_boundary(&mut fixture, child_lease);
    fixture
        .operation(
            AgentActor::User,
            &send(root, child.id, MailKind::Question, None, "Status?"),
        )
        .unwrap();
    let answer = claim(&mut fixture, child.id, 9).expect("an answer run");
    let lease = answer.run.lease();
    let request = settle(&mut fixture, lease);
    let first = fixture.store.execute(&request, 9).unwrap();
    let CommandResult::Tool(tool) = first.result.clone() else {
        panic!("expected the settled call");
    };
    assert_eq!(tool.state, ToolState::Settled);
    let node = tool.result_node_id.expect("a result in the conversation");
    let revision = fixture
        .store
        .get_branch(child.branch_id)
        .unwrap()
        .context_revision;
    // The same request replays; another settles nothing new.
    let replay = fixture
        .store
        .execute_with_disposition(&request, 10)
        .unwrap();
    assert_eq!(replay.disposition, CommandDisposition::Replayed);
    let another = settle(&mut fixture, lease);
    let again = fixture.store.execute(&another, 10).unwrap();
    let CommandResult::Tool(again) = again.result else {
        panic!("expected the settled call");
    };
    assert_eq!(again.result_node_id, Some(node));
    assert_eq!(
        fixture
            .store
            .get_branch(child.branch_id)
            .unwrap()
            .context_revision,
        revision
    );
}

/// A stopped root lends its run to a one-turn answer. The answer pairs a
/// lost tool call before writing its own response and returning the run.
#[test]
fn a_new_prompt_reuses_only_a_verified_answer_placeholder() {
    let mut fixture = Fixture::new();
    let (root, branch) = (fixture.root, fixture.branch);
    let (child, _, actor) = running(&mut fixture);
    let lease = fixture.run(root, branch);
    let id = ToolInvocationId::new();
    let arguments = serde_json::json!({"command": "make build"});
    let mut message = Message::text(Role::Assistant, "Building");
    message
        .content
        .push(ContentBlock::tool_call("build", "bash", arguments.clone()));
    for command in [
        Command::AppendNode {
            session_id: root,
            branch_id: branch,
            expected_revision: fixture.store.get_branch(branch).unwrap().context_revision,
            id: NodeId::new(),
            payload: NodePayload::Message(message),
            lease: Some(lease),
            consume_mail: None,
        },
        Command::PrepareTool {
            lease,
            id,
            call_id: "build".into(),
            name: "bash".into(),
            arguments: arguments.clone(),
            effect: EffectKind::Mutating,
        },
        Command::StartTool { lease, id },
        Command::BindToolProcess {
            lease,
            id,
            process: ProcessIdentity {
                pid: 123,
                start_identity: "then".into(),
                boot_identity: "boot".into(),
                process_group: None,
            },
        },
        Command::RequestRunPause { lease },
    ] {
        fixture
            .store
            .execute(&CommandRequest::new(command), 8)
            .unwrap();
    }
    let question = accepted(
        fixture
            .operation(
                actor,
                &send(child.id, root, MailKind::Question, None, "Still building?"),
            )
            .unwrap(),
    );
    run_state(&mut fixture, lease, RunState::Blocked);
    let AgentClaim::Started(answer) = fixture
        .store
        .try_claim_agent_turn_with(root, "fixture-qwen", PausedRootMail::OneTurn, 10)
        .unwrap()
    else {
        panic!("expected an answer run");
    };
    let lease = answer.run.lease();
    let node_id = NodeId::new();
    let placeholder = CommandRequest::new(Command::SettleUnrunCall {
        lease,
        call_id: "build".into(),
        name: "bash".into(),
        arguments,
        disposition: UnrunCall::UnknownPlaceholder,
        expected_revision: fixture.store.get_branch(branch).unwrap().context_revision,
        node_id,
    });
    fixture.store.execute(&placeholder, 10).unwrap();
    consume(&mut fixture, root, branch, lease, question.item.sequence);
    let InputAdvance::Finished(ended) = fixture.store.advance_input(lease, true, 13).unwrap()
    else {
        panic!("expected the answer run to end");
    };
    fixture.store.settle_agent_turn(ended.id, 13).unwrap();
    fixture.reopen();
    let before = fixture.store.get_branch(branch).unwrap();
    let prompt = CommandRequest::new(Command::BeginTurn {
        id: RunId::new(),
        session_id: root,
        branch_id: branch,
        expected_revision: before.context_revision,
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, "What changed?"),
        from_queue: None,
        supersede: Some(ended.lease()),
    });
    let refused = |store: &mut Store| {
        let sequence = store.last_event_sequence().unwrap();
        assert!(matches!(
            store.execute(&prompt, 14),
            Err(StoreError::Conflict(_))
        ));
        assert_eq!(store.last_event_sequence().unwrap(), sequence);
        assert_eq!(store.get_tool(id).unwrap().state, ToolState::OutcomeUnknown);
        assert_eq!(store.get_run(ended.id).unwrap(), *ended);
    };
    // A placeholder does not establish that the process exited.
    refused(&mut fixture.store);
    fixture
        .store
        .set_process_exit_check(|identity| identity.pid == 123);

    // Neither another node in this conversation nor a placeholder without
    // its exact receipt authorizes retiring the invocation.
    let db = rusqlite::Connection::open(&fixture.path).unwrap();
    let point_at = |node: NodeId| {
        db.execute(
            "UPDATE tools SET record = json_set(record, '$.result_node_id', ?1) WHERE id = ?2",
            [node.to_string(), id.to_string()],
        )
        .unwrap();
    };
    point_at(before.head.unwrap());
    refused(&mut fixture.store);
    point_at(node_id);
    db.execute(
        "UPDATE commands SET request_hash = 'wrong' || request_hash WHERE id = ?1",
        [placeholder.id.to_string()],
    )
    .unwrap();
    refused(&mut fixture.store);
    db.execute(
        "UPDATE commands SET request_hash = substr(request_hash, 6) WHERE id = ?1",
        [placeholder.id.to_string()],
    )
    .unwrap();

    let result = fixture.store.execute(&prompt, 15).unwrap();
    assert_eq!(fixture.store.execute(&prompt, 16).unwrap(), result);
    let tool = fixture.store.get_tool(id).unwrap();
    assert_eq!(tool.state, ToolState::Settled);
    assert_eq!(tool.result_node_id, Some(node_id));
    let outcome = tool.outcome.unwrap();
    assert!(outcome.is_error);
    assert_eq!(outcome.structured_content["outcome_unknown"], true);
    // Only the new user message was appended.
    assert_eq!(
        fixture.store.get_branch(branch).unwrap().context_revision,
        before.context_revision + 1
    );
}

/// The user's reconciliation tells the session quietly, once, and resumes
/// nothing.
#[test]
fn reconcile_tells_the_session_quietly_and_resumes_nothing() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    // The notice is agent mail: a journal has its tables once agents run.
    fixture.spawn(root);
    let lease = fixture.run(root, fixture.branch);
    let tool = ToolInvocationId::new();
    for command in [
        Command::PrepareTool {
            lease,
            id: tool,
            call_id: "build".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"command": "cargo build"}),
            effect: EffectKind::Mutating,
        },
        Command::StartTool { lease, id: tool },
        Command::SetRunState {
            lease,
            state: RunState::Interrupted,
            reason: Some("the daemon stopped".into()),
        },
    ] {
        fixture
            .store
            .execute(&CommandRequest::new(command), 4)
            .unwrap();
    }
    assert_eq!(
        fixture.store.get_tool(tool).unwrap().state,
        ToolState::OutcomeUnknown
    );
    let accepted = fixture.store.mailbox_cursor(root).unwrap().accepted;
    let reconcile = CommandRequest::new(Command::ReconcileTool {
        id: tool,
        outcome: ToolOutcome {
            content: vec![ContentBlock::text("The user recorded that it failed.")],
            is_error: true,
            structured_content: serde_json::Value::Null,
        },
    });
    fixture.store.execute(&reconcile, 5).unwrap();
    let inbox = fixture.store.read_agent_inbox(root, accepted, 10).unwrap();
    assert_eq!(inbox.len(), 1, "{inbox:?}");
    let notice = &inbox[0];
    assert_eq!(notice.item.mail.kind, MailKind::Status);
    assert_eq!(notice.item.mail.to, root);
    let context = notice.context.as_ref().unwrap();
    assert!(context.quiet);
    assert!(matches!(
        context.event,
        Some(MailEvent::Reconciled { tool: id, succeeded: false, .. }) if id == tool
    ));
    // Quiet mail starts no turn, and the run stays interrupted.
    assert!(!fixture.store.agent_wake_pending(root).unwrap());
    assert_eq!(
        fixture.store.get_run(lease.run_id).unwrap().state,
        RunState::Interrupted
    );
}

/// The child's turn stages all of its unread mail, as its executor does
/// before a model request.
fn stage(fixture: &mut Fixture, child: &AgentRecord, lease: RunLease) {
    let (cursor, items) = fixture.store.pending_agent_context(child.id, 64).unwrap();
    let through = items.last().expect("mail to stage").item.sequence;
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::MarkMailDelivered {
                session_id: child.id,
                through,
            }),
            8,
        )
        .unwrap();
    let revision = fixture
        .store
        .get_branch(child.branch_id)
        .unwrap()
        .context_revision;
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::AppendNode {
                session_id: child.id,
                branch_id: child.branch_id,
                expected_revision: revision,
                id: NodeId::new(),
                payload: NodePayload::AgentMail {
                    items,
                    framing: None,
                    envelope: None,
                },
                lease: Some(lease),
                consume_mail: Some(MailConsumption {
                    expected_consumed: cursor.consumed,
                    through,
                }),
            }),
            8,
        )
        .unwrap();
}

/// End a stopped answer run as the controller does, and settle its turn.
fn end_stopped(fixture: &mut Fixture, run: RunId, at: u64) -> Run {
    let ended = fixture.store.end_stopped_answer_run(run, at).unwrap();
    fixture.store.settle_agent_turn(run, at).unwrap();
    ended
}

fn wake(fixture: &mut Fixture, child: AgentId) {
    fixture
        .operation(
            AgentActor::User,
            &AgentRequest {
                id: CommandId::new(),
                command: AgentCommand::Wake { id: child },
            },
        )
        .unwrap();
}

/// A question the child's turn staged just before a pause stopped it is
/// consumed but unread. The paused child still answers it in one turn; an
/// answer run the user stops, or one that fails, waits for the user's wake.
#[test]
fn question_staged_before_a_pause_gets_an_answer_run() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, child_lease, _) = running(&mut fixture);
    let question = accepted(
        fixture
            .operation(
                AgentActor::User,
                &send(root, child.id, MailKind::Question, None, "Which file?"),
            )
            .unwrap(),
    );
    stage(&mut fixture, &child, child_lease);
    // The user pauses the child while its request is open.
    fixture
        .operation(AgentActor::User, &change(&child, AgentState::Paused))
        .unwrap();
    stop_at_boundary(&mut fixture, child_lease);
    fixture
        .store
        .settle_agent_turn(child_lease.run_id, 9)
        .unwrap();
    let cursor = fixture.store.mailbox_cursor(child.id).unwrap();
    assert_eq!((cursor.consumed, cursor.read), (1, 0));
    assert!(
        fixture
            .store
            .agent_candidates(None, 32)
            .unwrap()
            .contains(&child.id)
    );
    let answer = claim(&mut fixture, child.id, 10).expect("an answer run for the staged question");
    assert_eq!(answer.run.id, child_lease.run_id);
    assert_eq!(
        answer.trigger,
        AgentTurnTrigger::Mailbox {
            sequence: question.item.sequence,
            mail: Some(question.item.mail.id),
        }
    );

    // The user's Escape ends that answer run; it does not start again for
    // the same mail.
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::RequestRunPause {
                lease: answer.run.lease(),
            }),
            11,
        )
        .unwrap();
    run_state(&mut fixture, answer.run.lease(), RunState::Paused);
    let ended = end_stopped(&mut fixture, answer.run.id, 11);
    assert_eq!(ended.state, RunState::Paused);
    assert_eq!(
        fixture
            .store
            .try_claim_agent_turn(child.id, "fixture-qwen", 20_000)
            .unwrap(),
        AgentClaim::Idle
    );
    // The user's wake lets it try again.
    wake(&mut fixture, child.id);
    let answer = claim(&mut fixture, child.id, 30_000).expect("an answer run after the wake");

    // An answer run whose provider request failed leaves the question
    // unread, and the child cannot take a turn until the user wakes it.
    let failed = fixture.store.get_run(answer.run.id).unwrap();
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::SetRunState {
                lease: failed.lease(),
                state: RunState::Blocked,
                reason: Some("the provider refused the request".into()),
            }),
            31_000,
        )
        .unwrap();
    end_stopped(&mut fixture, answer.run.id, 31_000);
    assert_eq!(
        fixture
            .store
            .try_claim_agent_turn(child.id, "fixture-qwen", 40_000)
            .unwrap(),
        AgentClaim::Idle
    );
    wake(&mut fixture, child.id);
    let answer = claim(&mut fixture, child.id, 50_000).expect("an answer run after the wake");
    assert_eq!(
        answer.trigger,
        AgentTurnTrigger::Mailbox {
            sequence: question.item.sequence,
            mail: Some(question.item.mail.id),
        }
    );
    assert_eq!(
        fixture.store.get_agent(child.id).unwrap().paused_by(),
        Some(PauseCause::User)
    );
}

/// The self-addressed notes about a resume that `child` has not read.
fn resume_notes(fixture: &Fixture, child: AgentId) -> Vec<String> {
    let cursor = fixture.store.mailbox_cursor(child).unwrap();
    fixture
        .store
        .read_agent_inbox(child, cursor.consumed, 64)
        .unwrap()
        .into_iter()
        .filter(|envelope| {
            envelope.item.mail.from == child
                && matches!(
                    envelope.context.as_ref().and_then(|c| c.event.as_ref()),
                    Some(MailEvent::Resumed { .. })
                )
        })
        .map(|envelope| envelope.item.mail.body)
        .collect()
}

/// Every resume tells the resumed run first that its pause ended, but not
/// an answer run that executes when the resume comes: the run that resumes
/// the assignment after it reads the note instead.
#[test]
fn every_resume_tells_the_resumed_run_after_any_answer_run() {
    let mut fixture = Fixture::new();
    fixture.policy.root_fan_out = Some(NonZeroU16::MIN);
    let root = fixture.root;
    let (child, child_lease, _) = running(&mut fixture);
    let parent = parent(&mut fixture);
    fixture
        .operation(parent, &change(&child, AgentState::Paused))
        .unwrap();
    stop_at_boundary(&mut fixture, child_lease);
    fixture
        .store
        .settle_agent_turn(child_lease.run_id, 9)
        .unwrap();
    fixture
        .operation(parent, &follow_up(child.id, None))
        .unwrap();
    assert_eq!(
        resume_notes(&fixture, child.id),
        ["Your parent resumed you. Continue your assignment."]
    );
    let work = claim(&mut fixture, child.id, 10).expect("the child resumes its work");
    assert_eq!(work.run.id, child_lease.run_id);
    assert_eq!(resume_notes(&fixture, child.id).len(), 1, "no second note");

    stage(&mut fixture, &child, work.run.lease());

    // The user's resume during an answer run is told to the run after it.
    let running = fixture.store.get_agent(child.id).unwrap();
    fixture
        .operation(AgentActor::User, &change(&running, AgentState::Paused))
        .unwrap();
    stop_at_boundary(&mut fixture, work.run.lease());
    fixture.store.settle_agent_turn(work.run.id, 11).unwrap();
    accepted(
        fixture
            .operation(
                AgentActor::User,
                &send(root, child.id, MailKind::Question, None, "Which file?"),
            )
            .unwrap(),
    );
    let answer = claim(&mut fixture, child.id, 20_000).expect("an answer run");
    assert!(answer.answer.is_some());
    assert_eq!(fixture.room(root), 0);
    // The executing answer already occupies the child's only slot.
    // Its own resume can keep that slot without requiring a second one.
    let paused = fixture.store.get_agent(child.id).unwrap();
    fixture
        .operation(AgentActor::User, &change(&paused, AgentState::Pending))
        .unwrap();
    assert!(resume_notes(&fixture, child.id).is_empty());
    let receipt = fixture
        .store
        .execute(
            &CommandRequest::new(Command::EndAnswerRun {
                lease: answer.run.lease(),
            }),
            21_000,
        )
        .unwrap();
    let CommandResult::Run(ended) = receipt.result else {
        panic!("expected the ended run");
    };
    fixture.store.settle_agent_turn(ended.id, 21_000).unwrap();
    let work = claim(&mut fixture, child.id, 30_000).expect("the child resumes its work");
    assert_eq!(work.answer, None);
    assert_eq!(work.run.id, child_lease.run_id);
    assert_eq!(
        resume_notes(&fixture, child.id),
        ["Your pause ended. Continue your assignment."]
    );
}

/// Each answer run counts toward the hourly cap on mail-started turns,
/// although every one resumes the same paused run.
#[test]
fn answer_runs_on_one_paused_run_count_toward_the_hourly_cap() {
    const HOUR: u64 = 60 * 60 * 1_000;
    let mut fixture = Fixture::new();
    fixture.store.set_mail_limits(MailLimits {
        spacing_ms: 0,
        hourly_cap: 2,
        ..MailLimits::default()
    });
    let root = fixture.root;
    let (child, child_lease, _) = running(&mut fixture);
    let parent = parent(&mut fixture);
    fixture
        .operation(parent, &change(&child, AgentState::Paused))
        .unwrap();
    stop_at_boundary(&mut fixture, child_lease);
    fixture
        .store
        .settle_agent_turn(child_lease.run_id, 9)
        .unwrap();
    for at in [10, 20] {
        fixture
            .operation(
                parent,
                &send(root, child.id, MailKind::Question, None, "Which file?"),
            )
            .unwrap();
        let answer = claim(&mut fixture, child.id, at).expect("an answer run");
        assert_eq!(answer.run.id, child_lease.run_id);
        stage(&mut fixture, &child, answer.run.lease());
        fixture
            .store
            .execute(
                &CommandRequest::new(Command::EndAnswerRun {
                    lease: answer.run.lease(),
                }),
                at + 1,
            )
            .unwrap();
        fixture
            .store
            .settle_agent_turn(answer.run.id, at + 1)
            .unwrap();
    }
    let held = accepted(
        fixture
            .operation(
                parent,
                &send(root, child.id, MailKind::Question, None, "And now?"),
            )
            .unwrap(),
    );
    assert_eq!(
        delivery(&held).decision,
        DeliveryDecision::Deferred { until: 10 + HOUR }
    );
    assert_eq!(
        fixture
            .store
            .try_claim_agent_turn(child.id, "fixture-qwen", 30)
            .unwrap(),
        AgentClaim::Deferred(10 + HOUR)
    );
    let answer = claim(&mut fixture, child.id, 10 + HOUR).expect("an answer run after the hour");
    assert_eq!(answer.run.id, child_lease.run_id);
}

/// An answer run that ended, and that a restart then resumed again, ends as
/// it did: its run returns to the state it resumed it from.
#[test]
fn an_answer_run_resumed_after_it_ended_restores_its_run() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, child_lease, _) = running(&mut fixture);
    fixture
        .operation(AgentActor::User, &change(&child, AgentState::Paused))
        .unwrap();
    stop_at_boundary(&mut fixture, child_lease);
    fixture
        .store
        .settle_agent_turn(child_lease.run_id, 9)
        .unwrap();
    fixture
        .operation(
            AgentActor::User,
            &send(root, child.id, MailKind::Question, None, "Which file?"),
        )
        .unwrap();
    let answer = claim(&mut fixture, child.id, 10).expect("an answer run");
    stage(&mut fixture, &child, answer.run.lease());
    let end = |fixture: &mut Fixture, lease: RunLease, at: u64| {
        let receipt = fixture
            .store
            .execute(&CommandRequest::new(Command::EndAnswerRun { lease }), at)
            .unwrap();
        let CommandResult::Run(ended) = receipt.result else {
            panic!("expected the ended run");
        };
        ended
    };
    let ended = end(&mut fixture, answer.run.lease(), 11);
    assert_eq!(ended.state, RunState::Paused);
    assert!(fixture.store.answer_run_ended(ended.id).unwrap());
    // A restart before the controller settled the turn once interrupted the
    // restored run, and the claim resumed it in answer mode.
    run_state(&mut fixture, ended.lease(), RunState::Interrupted);
    let again = claim(&mut fixture, child.id, 12).expect("the answer run resumes");
    assert_eq!(
        again.answer.as_ref().map(|record| &record.resumed),
        answer.answer.as_ref().map(|record| &record.resumed)
    );
    let ended = end(&mut fixture, again.run.lease(), 13);
    assert_eq!(
        (ended.state, ended.pause_reason.as_deref()),
        (RunState::Paused, Some("user"))
    );
    fixture.store.settle_agent_turn(ended.id, 13).unwrap();
    assert_eq!(
        fixture.store.get_agent(child.id).unwrap().paused_by(),
        Some(PauseCause::User)
    );
}

/// A paused child's turn runs to its boundary and may send until it stops
/// there; agent changes are refused from the moment of the pause.
#[test]
fn a_pausing_turn_may_send_until_its_boundary() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    for by_user in [true, false] {
        let (child, child_lease, actor) = running(&mut fixture);
        let pauser = if by_user {
            AgentActor::User
        } else {
            parent(&mut fixture)
        };
        fixture
            .operation(pauser, &change(&child, AgentState::Paused))
            .unwrap();
        assert!(
            fixture
                .store
                .get_run(child_lease.run_id)
                .unwrap()
                .pause_requested
        );
        let sent = accepted(
            fixture
                .operation(
                    actor,
                    &send(child.id, root, MailKind::Update, None, "Halfway there."),
                )
                .unwrap(),
        );
        assert_eq!(sent.item.mail.from, child.id);
        let grandchild = fixture.operation(actor, &child_request(child.id));
        assert!(
            matches!(grandchild, Err(StoreError::Conflict(_))),
            "{grandchild:?}"
        );
        stop_at_boundary(&mut fixture, child_lease);
        let late = fixture.operation(
            actor,
            &send(child.id, root, MailKind::Update, None, "Too late."),
        );
        assert!(matches!(late, Err(StoreError::Conflict(_))), "{late:?}");
    }
}

/// The user's stop ends an answer run that began its own run, for a
/// finished child: the run completes and no live run is left behind.
#[test]
fn stopping_a_fresh_answer_run_completes_it() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, child_lease, _) = running(&mut fixture);
    run_state(&mut fixture, child_lease, RunState::Completed);
    fixture
        .operation(
            AgentActor::Controller,
            &change(&child, AgentState::Complete),
        )
        .unwrap();
    fixture
        .store
        .settle_agent_turn(child_lease.run_id, 4)
        .unwrap();
    let finished = fixture.store.get_agent(child.id).unwrap();
    fixture
        .operation(
            AgentActor::User,
            &send(root, child.id, MailKind::Question, None, "Still there?"),
        )
        .unwrap();
    let answer = claim(&mut fixture, child.id, 9).expect("an answer run");
    assert_eq!(answer.answer.as_ref().unwrap().resumed, None);
    stage(&mut fixture, &finished, answer.run.lease());
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::RequestRunPause {
                lease: answer.run.lease(),
            }),
            10,
        )
        .unwrap();
    run_state(&mut fixture, answer.run.lease(), RunState::Paused);
    let ended = end_stopped(&mut fixture, answer.run.id, 10);
    assert_eq!(
        (ended.state, ended.pause_requested),
        (RunState::Completed, false)
    );
    assert_eq!(fixture.store.active_run(child.id).unwrap(), None);
    assert_eq!(fixture.store.get_agent(child.id).unwrap(), finished);
    // The stopped answer run answered nothing, and waits for the user.
    assert_eq!(
        fixture
            .store
            .try_claim_agent_turn(child.id, "fixture-qwen", 20_000)
            .unwrap(),
        AgentClaim::Idle
    );
}

/// Start with ordinary mail to a running chat. Its sender only learns
/// about the later pause through a notice. Retrying that notice must
/// count each message once, and consumption must remove it from the count.
#[test]
fn held_counts_follow_a_late_pause_and_each_consumed_message() {
    let mut fixture = Fixture::new();
    let (root, branch) = (fixture.root, fixture.branch);
    let (child, _, actor) = running(&mut fixture);
    let lease = fixture.run(root, branch);
    let view = quip_store::MailView::running(PausedRootMail::Hold);
    let mut sequences = Vec::new();
    for body in ["First result.", "Second result."] {
        let envelope = accepted(
            fixture
                .operation(actor, &send(child.id, root, MailKind::Update, None, body))
                .unwrap(),
        );
        assert!(!matches!(
            delivery(&envelope).decision,
            DeliveryDecision::Held { .. }
        ));
        sequences.push(envelope.item.sequence);
    }
    assert!(
        fixture
            .store
            .mailbox_summary(root, view, 5)
            .unwrap()
            .held
            .is_none()
    );
    fixture
        .store
        .execute(&CommandRequest::new(Command::RequestRunPause { lease }), 8)
        .unwrap();
    run_state(&mut fixture, lease, RunState::Paused);
    for now in [9, 10] {
        fixture
            .store
            .notify_held_senders(lease.run_id, true, view.paused_root, now)
            .unwrap();
    }
    let summary = fixture.store.mailbox_summary(root, view, 10).unwrap();
    let held = summary.held.unwrap();
    assert_eq!(held.reason, HoldReason::UserPaused);
    assert_eq!(held.messages, 2);
    assert_eq!(
        fixture
            .store
            .mail_badges(root, view, 10)
            .unwrap()
            .unwrap()
            .held,
        2
    );
    let notes = |fixture: &Fixture| {
        fixture
            .store
            .checkpoint_notes(child.id)
            .unwrap()
            .unwrap_or_default()
    };
    assert!(notes(&fixture).contains("2 messages you sent to your parent"));
    let AgentClaim::Started(turn) = fixture
        .store
        .try_claim_agent_turn_with(root, "fixture-qwen", PausedRootMail::OneTurn, 11)
        .unwrap()
    else {
        panic!("expected an answer run")
    };
    consume(&mut fixture, root, branch, turn.run.lease(), sequences[0]);
    assert!(notes(&fixture).contains("1 message you sent to your parent"));
    consume(&mut fixture, root, branch, turn.run.lease(), sequences[1]);
    assert!(!notes(&fixture).contains("Held mail"));
    assert!(
        fixture
            .store
            .mailbox_summary(root, view, 12)
            .unwrap()
            .held
            .is_none()
    );
    assert_eq!(
        fixture
            .store
            .mail_badges(root, view, 12)
            .unwrap()
            .unwrap_or_default()
            .held,
        0
    );
}

/// A root the user paused tells the senders of its unread mail that it is
/// held, unless one-turn answers are on: then an answer run reads it.
#[test]
fn a_one_turn_root_sends_no_held_notices() {
    for (paused_root, notices) in [(PausedRootMail::Hold, 1), (PausedRootMail::OneTurn, 0)] {
        let mut fixture = Fixture::new();
        let root = fixture.root;
        let (child, _, actor) = running(&mut fixture);
        let root_lease = fixture.run(root, fixture.branch);
        fixture
            .operation(
                actor,
                &send(child.id, root, MailKind::Question, None, "Which file?"),
            )
            .unwrap();
        fixture
            .store
            .execute(
                &CommandRequest::new(Command::RequestRunPause { lease: root_lease }),
                8,
            )
            .unwrap();
        run_state(&mut fixture, root_lease, RunState::Paused);
        fixture
            .store
            .notify_held_senders(root_lease.run_id, true, paused_root, 9)
            .unwrap();
        let held = fixture
            .store
            .read_agent_inbox(child.id, 0, 64)
            .unwrap()
            .into_iter()
            .filter(|envelope| {
                matches!(
                    envelope.context.as_ref().and_then(|c| c.event.as_ref()),
                    Some(MailEvent::Held {
                        reason: HoldReason::UserPaused,
                        ..
                    })
                )
            })
            .count();
        assert_eq!(held, notices, "{paused_root:?}");
        let claim = fixture
            .store
            .try_claim_agent_turn_with(root, "fixture-qwen", paused_root, 10)
            .unwrap();
        assert_eq!(
            matches!(claim, AgentClaim::Started(_)),
            paused_root == PausedRootMail::OneTurn,
            "{claim:?}"
        );
    }
}

/// A root whose mail-started turn failed before reading its mail recovers
/// when the user resumes that turn, and a work turn is never held as
/// broken: the receipt says what the scheduler does.
#[test]
fn a_root_recovers_from_a_failed_mail_turn() {
    for resumes in [true, false] {
        let mut fixture = Fixture::new();
        let (root, branch) = (fixture.root, fixture.branch);
        let (child, _, actor) = running(&mut fixture);
        let first = accepted(
            fixture
                .operation(
                    actor,
                    &send(child.id, root, MailKind::Question, None, "Which file?"),
                )
                .unwrap(),
        );
        let turn = claim(&mut fixture, root, 10).expect("the mail starts a root turn");
        run_state(&mut fixture, turn.run.lease(), RunState::Blocked);
        fixture.store.settle_agent_turn(turn.run.id, 11).unwrap();
        let blocked = fixture.store.get_run(turn.run.id).unwrap();
        if resumes {
            let receipt = fixture
                .store
                .execute(
                    &CommandRequest::new(Command::ResumeRun {
                        run_id: blocked.id,
                        expected_epoch: blocked.epoch,
                    }),
                    12,
                )
                .unwrap();
            let CommandResult::Run(resumed) = receipt.result else {
                panic!("expected the resumed run");
            };
            consume(
                &mut fixture,
                root,
                branch,
                resumed.lease(),
                first.item.sequence,
            );
            run_state(&mut fixture, resumed.lease(), RunState::Completed);
        } else {
            run_state(&mut fixture, blocked.lease(), RunState::Cancelled);
        }
        let next = accepted(
            fixture
                .operation(
                    actor,
                    &send(child.id, root, MailKind::Question, None, "And the other?"),
                )
                .unwrap(),
        );
        // Spaced after the failed turn, but not held.
        assert!(
            matches!(delivery(&next).decision, DeliveryDecision::Deferred { .. }),
            "resumes: {resumes}: {:?}",
            delivery(&next)
        );
        assert!(
            claim(&mut fixture, root, 20_000).is_some(),
            "resumes: {resumes}"
        );
    }
}

/// An answer run's record counts its model requests, and the restart that
/// resumes it counts the request it may have cut short, so the bound holds
/// across restarts.
#[test]
fn an_answer_run_counts_its_requests_across_restarts() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let (child, child_lease, _) = running(&mut fixture);
    fixture
        .operation(AgentActor::User, &change(&child, AgentState::Paused))
        .unwrap();
    stop_at_boundary(&mut fixture, child_lease);
    fixture
        .store
        .settle_agent_turn(child_lease.run_id, 9)
        .unwrap();
    fixture
        .operation(
            AgentActor::User,
            &send(root, child.id, MailKind::Question, None, "Which file?"),
        )
        .unwrap();
    let answer = claim(&mut fixture, child.id, 10).expect("an answer run");
    let requests = |fixture: &Fixture| {
        fixture
            .store
            .agent_turn(answer.run.id)
            .unwrap()
            .unwrap()
            .answer
            .unwrap()
            .requests
    };
    assert_eq!(requests(&fixture), 0);
    // Each response counts: one appended in full, one cut short.
    for payload in [
        NodePayload::Message(Message::text(Role::Assistant, "Looking.")),
        NodePayload::InterruptedAssistant {
            run_id: answer.run.id,
            content: vec![ContentBlock::text("Still loo")],
            model: None,
            usage: None,
            reason: "the provider stopped".into(),
            partial_response: serde_json::Value::Null,
            failure: None,
        },
    ] {
        let revision = fixture
            .store
            .get_branch(child.branch_id)
            .unwrap()
            .context_revision;
        fixture
            .store
            .execute(
                &CommandRequest::new(Command::AppendNode {
                    session_id: child.id,
                    branch_id: child.branch_id,
                    expected_revision: revision,
                    id: NodeId::new(),
                    payload,
                    lease: Some(answer.run.lease()),
                    consume_mail: None,
                }),
                11,
            )
            .unwrap();
    }
    assert_eq!(requests(&fixture), 2);
    // A restart interrupts the run; resuming it counts one more.
    run_state(&mut fixture, answer.run.lease(), RunState::Interrupted);
    let resumed = claim(&mut fixture, child.id, 12).expect("the answer run resumes");
    assert_eq!(resumed.answer.unwrap().requests, 3);
}

fn root_answer_with_steering() -> (Fixture, RunLease, MailSequence) {
    let mut fixture = Fixture::new();
    let (root, branch) = (fixture.root, fixture.branch);
    let (child, _, actor) = running(&mut fixture);
    let root_lease = fixture.run(root, branch);
    let question = accepted(
        fixture
            .operation(
                actor,
                &send(child.id, root, MailKind::Question, None, "Which file?"),
            )
            .unwrap(),
    );
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::RequestRunPause { lease: root_lease }),
            8,
        )
        .unwrap();
    run_state(&mut fixture, root_lease, RunState::Paused);
    let AgentClaim::Started(answer) = fixture
        .store
        .try_claim_agent_turn_with(root, "fixture-qwen", PausedRootMail::OneTurn, 10)
        .unwrap()
    else {
        panic!("expected an answer run");
    };
    let lease = answer.run.lease();
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::QueueInput {
                session_id: root,
                branch_id: branch,
                lease,
                input: QueuedInput {
                    id: NodeId::new(),
                    kind: QueuedInputKind::Steering,
                    text: "Also check the tests.".into(),
                    expanded: None,
                    attachments: Vec::new(),
                },
            }),
            11,
        )
        .unwrap();
    (fixture, lease, question.item.sequence)
}

/// A paused root lends its run ID to an answer. Its queue must survive
/// both immediate and delayed pause receipts, even across an answer restart.
#[test]
fn escape_preserves_a_borrowed_turns_queue_through_answer_settlement() {
    for restart in [false, true] {
        let (mut fixture, mut lease, _) = root_answer_with_steering();
        let (session_id, branch_id) = (fixture.root, fixture.branch);
        if restart {
            run_state(&mut fixture, lease, RunState::Interrupted);
            let AgentClaim::Started(answer) = fixture
                .store
                .try_claim_agent_turn_with(session_id, "fixture-qwen", PausedRootMail::OneTurn, 12)
                .unwrap()
            else {
                panic!("expected the answer to resume");
            };
            lease = answer.run.lease();
            assert_eq!(answer.answer.unwrap().epoch, Some(lease.epoch));
        }
        let take = |lease| {
            CommandRequest::new(Command::TakePausedInputs {
                session_id,
                branch_id,
                lease,
                max_bytes: 1024,
            })
        };
        let pause = |lease| CommandRequest::new(Command::RequestRunPause { lease });
        fixture.store.execute(&pause(lease), 13).unwrap();
        let held = |store: &mut Store, now| {
            let receipt = store.execute(&take(lease), now).unwrap();
            assert_eq!(receipt.result, CommandResult::TakenInputs(Vec::new()));
            assert_eq!(store.queued_inputs(session_id, branch_id).unwrap().len(), 1);
        };
        held(&mut fixture.store, 14);
        run_state(&mut fixture, lease, RunState::Paused);
        let ended = end_stopped(&mut fixture, lease.run_id, 15);
        assert!(fixture.store.answer_run(lease.run_id).unwrap().is_none());
        held(&mut fixture.store, 16);

        // A later ordinary resume reuses the same ID. It can take its
        // own queue. Explicit Alt+Up also remains available without resume.
        let request = if restart {
            CommandRequest::new(Command::TakeQueuedInputs {
                session_id,
                branch_id,
                max_bytes: 1024,
            })
        } else {
            let resume = CommandRequest::new(Command::ResumeRun {
                run_id: ended.id,
                expected_epoch: ended.epoch,
            });
            let CommandResult::Run(resumed) = fixture.store.execute(&resume, 17).unwrap().result
            else {
                panic!("expected the ordinary turn to resume");
            };
            fixture.store.execute(&pause(resumed.lease()), 18).unwrap();
            assert!(matches!(
                fixture.store.execute(&take(lease), 19),
                Err(StoreError::Conflict(_))
            ));
            take(resumed.lease())
        };
        let receipt = fixture.store.execute(&request, 20).unwrap();
        assert!(matches!(receipt.result, CommandResult::TakenInputs(items)
            if items.len() == 1 && items[0].text.complete() == Some("Also check the tests.")));
    }
}

/// What the user types while a paused root answers mail waits, like input
/// to any paused chat, until the user resumes the chat: the answer run
/// answers its mail and the chat stays paused.
#[test]
fn input_typed_during_a_paused_roots_answer_run_waits_for_the_resume() {
    let (mut fixture, lease, sequence) = root_answer_with_steering();
    let (root, branch) = (fixture.root, fixture.branch);
    assert!(matches!(
        fixture.store.advance_input(lease, false, 12).unwrap(),
        InputAdvance::Empty
    ));
    consume(&mut fixture, root, branch, lease, sequence);
    let InputAdvance::Finished(ended) = fixture.store.advance_input(lease, true, 13).unwrap()
    else {
        panic!("expected the answer run to end");
    };
    assert_eq!(ended.state, RunState::Paused);
    fixture.store.settle_agent_turn(ended.id, 13).unwrap();
    assert_eq!(fixture.store.queued_inputs(root, branch).unwrap().len(), 1);
    // The user's resume sends it.
    let receipt = fixture
        .store
        .execute(
            &CommandRequest::new(Command::ResumeRun {
                run_id: ended.id,
                expected_epoch: ended.epoch,
            }),
            14,
        )
        .unwrap();
    let CommandResult::Run(resumed) = receipt.result else {
        panic!("expected the resumed run");
    };
    assert!(matches!(
        fixture
            .store
            .advance_input(resumed.lease(), false, 15)
            .unwrap(),
        InputAdvance::Appended
    ));
    assert!(
        fixture
            .store
            .queued_inputs(root, branch)
            .unwrap()
            .is_empty()
    );
}

/// An answer run takes no queued input even when the queue modes deliver
/// every input together: neither boundary appends steering or follow-ups,
/// and all of them wait for the user's resume.
#[test]
fn an_answer_run_takes_no_queued_input_in_all_mode() {
    use quip_store::InputBoundary;
    let mut fixture = Fixture::new();
    let (root, branch) = (fixture.root, fixture.branch);
    let (child, _, actor) = running(&mut fixture);
    let root_lease = fixture.run(root, branch);
    let question = accepted(
        fixture
            .operation(
                actor,
                &send(child.id, root, MailKind::Question, None, "Which file?"),
            )
            .unwrap(),
    );
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::RequestRunPause { lease: root_lease }),
            8,
        )
        .unwrap();
    run_state(&mut fixture, root_lease, RunState::Paused);
    let AgentClaim::Started(answer) = fixture
        .store
        .try_claim_agent_turn_with(root, "fixture-qwen", PausedRootMail::OneTurn, 10)
        .unwrap()
    else {
        panic!("expected an answer run");
    };
    let lease = answer.run.lease();
    for (kind, text) in [
        (QueuedInputKind::Steering, "Also check the tests."),
        (QueuedInputKind::FollowUp, "Then the docs."),
        (QueuedInputKind::Steering, "And the changelog."),
    ] {
        fixture
            .store
            .execute(
                &CommandRequest::new(Command::QueueInput {
                    session_id: root,
                    branch_id: branch,
                    lease,
                    input: QueuedInput {
                        id: NodeId::new(),
                        kind,
                        text: text.into(),
                        expanded: None,
                        attachments: Vec::new(),
                    },
                }),
                11,
            )
            .unwrap();
    }
    let all = QueueDelivery::new(
        QueueModes {
            steering: QueueMode::All,
            follow_up: QueueMode::All,
        },
        u64::MAX,
    );
    let nodes = |fixture: &Fixture| fixture.store.read_branch(branch, None, 100).unwrap().len();
    let before = nodes(&fixture);
    assert!(matches!(
        fixture
            .store
            .advance_input_with(lease, InputBoundary::Request, all, 12)
            .unwrap(),
        InputAdvance::Empty
    ));
    consume(&mut fixture, root, branch, lease, question.item.sequence);
    let after_mail = nodes(&fixture);
    let InputAdvance::Finished(ended) = fixture
        .store
        .advance_input_with(lease, InputBoundary::Final, all, 13)
        .unwrap()
    else {
        panic!("expected the answer run to end");
    };
    assert_eq!(ended.state, RunState::Paused);
    assert!(after_mail > before, "the mail was consumed");
    assert_eq!(nodes(&fixture), after_mail, "no queued input was appended");
    assert_eq!(fixture.store.queued_inputs(root, branch).unwrap().len(), 3);
}

/// Answer runs started by each other's mail stop at three: the third's mail
/// is held with the chain limit and starts nothing.
#[test]
fn answer_run_chains_stop_at_three() {
    let mut fixture = Fixture::new();
    fixture.store.set_mail_limits(MailLimits {
        spacing_ms: 0,
        ..MailLimits::default()
    });
    fixture.policy.paused_root = PausedRootMail::OneTurn;
    let (root, branch) = (fixture.root, fixture.branch);
    let (child, child_lease, _) = running(&mut fixture);
    run_state(&mut fixture, child_lease, RunState::Completed);
    fixture
        .operation(AgentActor::User, &change(&child, AgentState::Paused))
        .unwrap();
    fixture
        .store
        .settle_agent_turn(child_lease.run_id, 4)
        .unwrap();
    // Both paused participants can answer mail without resuming work.
    let root_lease = fixture.run(root, branch);
    let completion = fixture.store.mailbox_cursor(root).unwrap().accepted;
    consume(&mut fixture, root, branch, root_lease, completion);
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::RequestRunPause { lease: root_lease }),
            5,
        )
        .unwrap();
    run_state(&mut fixture, root_lease, RunState::Paused);
    let paused = fixture.store.get_agent(child.id).unwrap();
    // The user's question starts a chain of one.
    let mut last = accepted(
        fixture
            .operation(
                AgentActor::User,
                &send(root, child.id, MailKind::Question, None, "Ready?"),
            )
            .unwrap(),
    );
    let mut at = 10;
    for (chain, (from, to)) in [(child.id, root), (root, child.id), (child.id, root)]
        .into_iter()
        .enumerate()
    {
        let AgentClaim::Started(answer) = fixture
            .store
            .try_claim_agent_turn_with(from, "fixture-qwen", PausedRootMail::OneTurn, at)
            .unwrap()
        else {
            panic!("expected answer run {}", chain + 1);
        };
        assert_eq!(answer.answer.as_ref().unwrap().chain as usize, chain + 1);
        let lease = answer.run.lease();
        if from == root {
            consume(&mut fixture, root, branch, lease, last.item.sequence);
        } else {
            stage(&mut fixture, &paused, lease);
        }
        last = accepted(
            fixture
                .operation(
                    AgentActor::Session { id: from, lease },
                    &send(from, to, MailKind::Question, None, "And you?"),
                )
                .unwrap(),
        );
        fixture
            .store
            .execute(
                &CommandRequest::new(Command::EndAnswerRun { lease }),
                at + 1,
            )
            .unwrap();
        fixture
            .store
            .settle_agent_turn(answer.run.id, at + 1)
            .unwrap();
        at += 10;
    }
    assert_eq!(
        delivery(&last).decision,
        DeliveryDecision::Held {
            reason: HoldReason::ChainLimit
        }
    );
    assert_eq!(
        fixture
            .store
            .try_claim_agent_turn_with(root, "fixture-qwen", PausedRootMail::OneTurn, at)
            .unwrap(),
        AgentClaim::Idle
    );
}

/// Mail to a root whose turn was interrupted is held with that reason, its
/// receipt names what resumes it, and it starts no turn.
#[test]
fn interrupted_root_holds_mail_with_its_action() {
    let mut fixture = Fixture::new();
    let (root, branch) = (fixture.root, fixture.branch);
    let (child, _, actor) = running(&mut fixture);
    let root_lease = fixture.run(root, branch);
    run_state(&mut fixture, root_lease, RunState::Interrupted);
    let sent = accepted(
        fixture
            .operation(
                actor,
                &send(child.id, root, MailKind::Question, None, "Still there?"),
            )
            .unwrap(),
    );
    assert_eq!(
        delivery(&sent).decision,
        DeliveryDecision::Held {
            reason: HoldReason::Interrupted
        }
    );
    assert!(
        delivery(&sent)
            .text
            .contains("was interrupted and waits for the user to resume it"),
        "{:?}",
        delivery(&sent)
    );
    assert!(claim(&mut fixture, root, 10).is_none());
}

/// Mail limits that let mail-started turns follow each other at once.
fn no_spacing(fixture: &mut Fixture) {
    fixture.store.set_mail_limits(MailLimits {
        spacing_ms: 0,
        ..MailLimits::default()
    });
}

/// The root answers the question of `child`, which waits for the answer, in
/// an ordinary turn of its own.
fn root_answers(fixture: &mut Fixture, child: &AgentRecord, question: &AgentMailEnvelope) {
    let (root, branch) = (fixture.root, fixture.branch);
    let lease = fixture.run(root, branch);
    consume(fixture, root, branch, lease, question.item.sequence);
    fixture
        .operation(
            AgentActor::Session { id: root, lease },
            &send(
                root,
                child.id,
                MailKind::Answer,
                Some(question.item.mail.id),
                "Keep it.",
            ),
        )
        .unwrap();
    run_state(fixture, lease, RunState::Completed);
}

/// The one-turn answer run that a busy directory starts for `session`.
fn busy_answer_run(
    fixture: &mut Fixture,
    session: SessionId,
    at: u64,
) -> quip_store::AgentTurnClaim {
    let AgentClaim::Started(claim) = fixture
        .store
        .try_claim_answer_run(session, "fixture-qwen", PausedRootMail::Hold, at)
        .unwrap()
    else {
        panic!("expected a busy answer run");
    };
    assert!(claim.answer.as_ref().is_some_and(|record| record.busy));
    *claim
}

/// The user presses Esc in the run of `lease`, which stops there.
fn escape(fixture: &mut Fixture, lease: RunLease) {
    fixture
        .store
        .execute(&CommandRequest::new(Command::RequestRunPause { lease }), 9)
        .unwrap();
    run_state(fixture, lease, RunState::Paused);
}

/// The status events of the mail `session` has not read.
fn unread_events(fixture: &Fixture, session: SessionId) -> Vec<MailEvent> {
    let cursor = fixture.store.mailbox_cursor(session).unwrap();
    fixture
        .store
        .read_agent_inbox(session, cursor.read, 64)
        .unwrap()
        .into_iter()
        .filter_map(|envelope| envelope.context.and_then(|context| context.event))
        .collect()
}

/// Esc in a busy answer run is Esc in the work turn it took the place of:
/// the waiting agent is paused by the user, its parent hears so, and nothing
/// starts once the directory is free. A root's run just ends, owing nothing.
/// The user's resume starts the agent's turn with the note that says so.
#[test]
fn escape_in_a_busy_answer_run_stops_the_chat() {
    use quip_store::AgentTurnTrigger;
    let mut fixture = Fixture::new();
    no_spacing(&mut fixture);
    let (root, branch) = (fixture.root, fixture.branch);
    let (child, question) = child_awaiting_answer(&mut fixture);

    // The root's run reads the question, and the user stops it.
    let answering = busy_answer_run(&mut fixture, root, 6);
    let lease = answering.run.lease();
    consume(&mut fixture, root, branch, lease, question.item.sequence);
    escape(&mut fixture, lease);
    let ended = end_stopped(&mut fixture, answering.run.id, 7);
    assert_eq!(ended.state, RunState::Completed);
    assert!(!candidates(&fixture).contains(&root));
    assert!(claim(&mut fixture, root, 8).is_none());

    // The user's turn answers, and the child's run reads the answer; the
    // user stops that run too.
    let lease = fixture.run(root, branch);
    fixture
        .operation(
            AgentActor::Session { id: root, lease },
            &send(
                root,
                child.id,
                MailKind::Answer,
                Some(question.item.mail.id),
                "Keep it.",
            ),
        )
        .unwrap();
    run_state(&mut fixture, lease, RunState::Completed);
    let answering = busy_answer_run(&mut fixture, child.id, 9);
    let lease = answering.run.lease();
    let waiting = fixture.store.get_agent(child.id).unwrap();
    stage(&mut fixture, &waiting, lease);
    escape(&mut fixture, lease);
    let ended = end_stopped(&mut fixture, answering.run.id, 10);
    assert_eq!(ended.state, RunState::Completed);
    let stopped = fixture.store.get_agent(child.id).unwrap();
    assert_eq!(
        (stopped.state, stopped.paused_by()),
        (AgentState::Paused, Some(PauseCause::User))
    );
    assert!(unread_events(&fixture, root).contains(&MailEvent::Paused {
        cause: PauseCause::User
    }));
    assert!(!candidates(&fixture).contains(&child.id));
    assert!(claim(&mut fixture, child.id, 20_000).is_none());

    // The user resumes it: its turn reads the note about the resume, not
    // that its directory is free.
    fixture
        .operation(AgentActor::User, &change(&stopped, AgentState::Pending))
        .unwrap();
    assert_eq!(resume_notes(&fixture, child.id).len(), 1);
    let work = claim(&mut fixture, child.id, 20_001).expect("the resumed turn");
    assert_eq!(work.answer, None);
    assert_eq!(work.trigger, AgentTurnTrigger::Initial);
}

/// A busy answer run that fails before it stages its mail leaves the mail
/// unread, and the mail starts the agent's work turn once the directory is
/// free. One that fails after it staged the mail, which is then part of the
/// agent's conversation, owes that turn instead. The agent keeps waiting
/// either way.
#[test]
fn a_failed_busy_answer_run_owes_a_turn_only_for_mail_it_staged() {
    use quip_store::AgentTurnTrigger;
    for staged in [false, true] {
        let mut fixture = Fixture::new();
        no_spacing(&mut fixture);
        let (child, question) = child_awaiting_answer(&mut fixture);
        root_answers(&mut fixture, &child, &question);
        let answering = busy_answer_run(&mut fixture, child.id, 8);
        let lease = answering.run.lease();
        let waiting = fixture.store.get_agent(child.id).unwrap();
        if staged {
            stage(&mut fixture, &waiting, lease);
        }
        run_state(&mut fixture, lease, RunState::Blocked);
        end_stopped(&mut fixture, answering.run.id, 9);
        assert_eq!(
            fixture.store.get_agent(child.id).unwrap(),
            waiting,
            "{staged}"
        );
        let busy = fixture
            .store
            .try_claim_answer_run(child.id, "fixture-qwen", PausedRootMail::Hold, 10)
            .unwrap();
        assert!(matches!(busy, AgentClaim::Idle), "{staged}: {busy:?}");
        let work = claim(&mut fixture, child.id, 11).expect("the child's work turn");
        assert_eq!(work.answer, None);
        if staged {
            assert_eq!(work.trigger, AgentTurnTrigger::DirectoryFree);
        } else {
            assert!(
                matches!(work.trigger, AgentTurnTrigger::Mailbox { .. }),
                "{:?}",
                work.trigger
            );
        }
    }
}

/// A child its parent paused and then resumed is pending with the run it
/// stopped. While its directory is busy it still answers mail in one turn:
/// the answer run resumes the stopped run and puts it back, and the child's
/// work resumes that run once the directory is free. Esc in such a run
/// pauses the child.
#[test]
fn a_resumed_child_answers_while_its_directory_is_busy() {
    use quip_store::AgentTurnTrigger;
    for escaped in [false, true] {
        let mut fixture = Fixture::new();
        no_spacing(&mut fixture);
        let root = fixture.root;
        let (child, child_lease, _) = running(&mut fixture);
        let parent = parent(&mut fixture);
        fixture
            .operation(parent, &change(&child, AgentState::Paused))
            .unwrap();
        let stopped = stop_at_boundary(&mut fixture, child_lease);
        fixture
            .operation(parent, &follow_up(child.id, None))
            .unwrap();
        let resumed = fixture.store.get_agent(child.id).unwrap();
        assert_eq!(resumed.state, AgentState::Pending);
        fixture
            .operation(
                parent,
                &send(
                    root,
                    child.id,
                    MailKind::Question,
                    None,
                    "Where did you stop?",
                ),
            )
            .unwrap();
        let answering = busy_answer_run(&mut fixture, child.id, 9);
        assert_eq!(answering.run.id, stopped.id);
        assert_eq!(
            answering
                .answer
                .as_ref()
                .and_then(|record| record.resumed.as_ref())
                .map(|ret| ret.state),
            Some(RunState::Paused)
        );
        let lease = answering.run.lease();
        stage(&mut fixture, &resumed, lease);
        if escaped {
            escape(&mut fixture, lease);
            let ended = end_stopped(&mut fixture, stopped.id, 10);
            assert_eq!(ended.state, RunState::Paused);
            let paused = fixture.store.get_agent(child.id).unwrap();
            assert_eq!(
                (paused.state, paused.paused_by()),
                (AgentState::Paused, Some(PauseCause::User))
            );
            assert!(claim(&mut fixture, child.id, 20_000).is_none());
            continue;
        }
        let through = fixture.store.mailbox_cursor(child.id).unwrap().consumed;
        consume(&mut fixture, child.id, child.branch_id, lease, through);
        let InputAdvance::Finished(ended) = fixture.store.advance_input(lease, true, 10).unwrap()
        else {
            panic!("expected the answer run to end");
        };
        assert_eq!(ended.state, RunState::Paused);
        fixture.store.settle_agent_turn(ended.id, 10).unwrap();
        assert_eq!(fixture.store.get_agent(child.id).unwrap(), resumed);
        let busy = fixture
            .store
            .try_claim_answer_run(child.id, "fixture-qwen", PausedRootMail::Hold, 11)
            .unwrap();
        assert!(matches!(busy, AgentClaim::Idle), "{busy:?}");
        let work = claim(&mut fixture, child.id, 12).expect("the child's work turn");
        assert_eq!(work.run.id, stopped.id);
        assert_eq!(work.answer, None);
        assert_eq!(work.trigger, AgentTurnTrigger::DirectoryFree);
        assert_eq!(work.run.state, RunState::Running);
    }
}

fn busy_input(run: &Run, kind: QueuedInputKind) -> CommandRequest {
    CommandRequest::new(Command::QueueInput {
        session_id: run.session_id,
        branch_id: run.branch_id,
        lease: run.lease(),
        input: QueuedInput {
            id: NodeId::new(),
            kind,
            text: "Also check the tests.".into(),
            expanded: None,
            attachments: Vec::new(),
        },
    })
}

/// A journal-only send cannot schedule work. Even a saved chat needs
/// ordinary Enter and the current answer's lease to defer a prompt.
#[test]
fn a_busy_reply_refuses_journal_only_input_follow_ups_and_stale_leases() {
    let mut fixture = Fixture::new();
    let (root, branch) = (fixture.root, fixture.branch);
    child_awaiting_answer(&mut fixture);
    let mut run = busy_answer_run(&mut fixture, root, 6).run;
    let enter = busy_input(&run, QueuedInputKind::Steering);
    let follow = busy_input(&run, QueuedInputKind::FollowUp);
    for refused in [
        fixture.store.execute(&enter, 7),
        fixture.store.execute(&follow, 7),
        fixture.store.queue_saved_input(&follow, 7),
    ] {
        assert!(
            matches!(&refused, Err(StoreError::Conflict(message))
                if message == "a shared child is still working in this directory"),
            "{refused:?}"
        );
    }
    run.epoch += 1;
    let stale = busy_input(&run, QueuedInputKind::Steering);
    assert!(matches!(
        fixture.store.queue_saved_input(&stale, 8),
        Err(StoreError::Conflict(_))
    ));
    assert!(
        fixture
            .store
            .queued_inputs(root, branch)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn escape_in_a_busy_root_answer_keeps_saved_input_editable_without_starting_it() {
    let mut fixture = Fixture::new();
    let (root, branch) = (fixture.root, fixture.branch);
    let (_, question) = child_awaiting_answer(&mut fixture);
    let run = busy_answer_run(&mut fixture, root, 6).run;
    let enter = busy_input(&run, QueuedInputKind::Steering);
    let receipt = fixture.store.queue_saved_input(&enter, 7).unwrap();
    let CommandResult::QueuedInput(id) = receipt.result else {
        panic!("expected a saved message");
    };
    assert_eq!(fixture.store.queue_saved_input(&enter, 8).unwrap(), receipt);
    let queued = fixture.store.queued_inputs(root, branch).unwrap();
    assert!(matches!(queued.as_slice(), [row] if row.id == Some(id) && row.waiting_for_workspace));
    assert!(
        fixture
            .store
            .claim_workspace_inputs(root, 8)
            .unwrap()
            .is_none()
    );

    consume(
        &mut fixture,
        root,
        branch,
        run.lease(),
        question.item.sequence,
    );
    escape(&mut fixture, run.lease());
    assert_eq!(
        end_stopped(&mut fixture, run.id, 10).state,
        RunState::Completed
    );
    // A lost receipt can arrive after Esc. Replay must not rearm delivery.
    assert_eq!(
        fixture.store.queue_saved_input(&enter, 11).unwrap(),
        receipt
    );
    assert!(
        fixture
            .store
            .claim_workspace_inputs(root, 12)
            .unwrap()
            .is_none()
    );
    let queued = fixture.store.queued_inputs(root, branch).unwrap();
    assert!(matches!(queued.as_slice(), [row] if row.id == Some(id) && !row.waiting_for_workspace));
    let take = CommandRequest::new(Command::TakeQueuedInput {
        session_id: root,
        branch_id: branch,
        id,
        max_bytes: 100,
    });
    let CommandResult::TakenInputs(items) = fixture.store.execute(&take, 13).unwrap().result else {
        panic!("expected the saved text for editing");
    };
    assert!(matches!(items.as_slice(), [item]
        if item.id == id && item.text.complete() == Some("Also check the tests.")));
}

/// A child's completion that an idle root reads in a busy answer run owes
/// the root the work turn it would have started: the root takes it once the
/// directory is free, or the user's own turn takes its place.
#[test]
fn a_root_takes_the_turn_its_busy_answer_run_owes() {
    use quip_store::AgentTurnTrigger;
    for by_user in [false, true] {
        let mut fixture = Fixture::new();
        no_spacing(&mut fixture);
        let (root, branch) = (fixture.root, fixture.branch);
        let (child, child_lease, _) = running(&mut fixture);
        run_state(&mut fixture, child_lease, RunState::Completed);
        fixture
            .operation(
                AgentActor::Controller,
                &change(&child, AgentState::Complete),
            )
            .unwrap();
        fixture
            .store
            .settle_agent_turn(child_lease.run_id, 4)
            .unwrap();
        assert!(
            matches!(
                unread_events(&fixture, root).as_slice(),
                [MailEvent::Completed { .. }]
            ),
            "{:?}",
            unread_events(&fixture, root)
        );
        let answering = busy_answer_run(&mut fixture, root, 10);
        let lease = answering.run.lease();
        let through = fixture.store.mailbox_cursor(root).unwrap().accepted;
        consume(&mut fixture, root, branch, lease, through);
        let InputAdvance::Finished(ended) = fixture.store.advance_input(lease, true, 11).unwrap()
        else {
            panic!("expected the answer run to end");
        };
        fixture.store.settle_agent_turn(ended.id, 11).unwrap();
        assert!(candidates(&fixture).contains(&root));
        let busy = fixture
            .store
            .try_claim_answer_run(root, "fixture-qwen", PausedRootMail::Hold, 12)
            .unwrap();
        assert!(matches!(busy, AgentClaim::Idle), "{busy:?}");
        if by_user {
            let lease = fixture.run(root, branch);
            run_state(&mut fixture, lease, RunState::Completed);
        } else {
            let work = claim(&mut fixture, root, 13).expect("the root's work turn");
            assert_eq!(work.answer, None);
            assert_eq!(work.trigger, AgentTurnTrigger::DirectoryFree);
            run_state(&mut fixture, work.run.lease(), RunState::Completed);
            fixture.store.settle_agent_turn(work.run.id, 14).unwrap();
        }
        assert!(!candidates(&fixture).contains(&root), "{by_user}");
        assert!(claim(&mut fixture, root, 15).is_none(), "{by_user}");
    }
}

/// An asker that reads other mail in a busy answer run, such as an update
/// from its own child, keeps waiting for its answer: its question counts as
/// waited on, and its turn once the directory is free says it may go on
/// waiting. A parent's pause during the run drops that turn: the parent's
/// resume starts the child's turn with the note that says it was resumed.
#[test]
fn an_asker_keeps_waiting_through_a_busy_answer_run() {
    use quip_store::{AgentTurnTrigger, MailView};
    for interrupted in [false, true] {
        let mut fixture = Fixture::new();
        no_spacing(&mut fixture);
        let root = fixture.root;
        let (child, _) = child_awaiting_answer(&mut fixture);
        let view = MailView::running(PausedRootMail::Hold);
        let waited = |fixture: &Fixture| {
            fixture
                .store
                .mailbox_summary(root, view, 50)
                .unwrap()
                .questions
                .iter()
                .map(|question| question.waiting)
                .collect::<Vec<_>>()
        };
        assert_eq!(waited(&fixture), [true]);
        let grandchild = fixture.spawn(child.id);
        let lease = fixture
            .store
            .claim_agent_turn(grandchild.id, "fixture-qwen", 6)
            .unwrap()
            .expect("the grandchild's turn")
            .run
            .lease();
        fixture
            .operation(
                AgentActor::Session {
                    id: grandchild.id,
                    lease,
                },
                &send(grandchild.id, child.id, MailKind::Update, None, "Halfway."),
            )
            .unwrap();
        let answering = busy_answer_run(&mut fixture, child.id, 8);
        let lease = answering.run.lease();
        let waiting = fixture.store.get_agent(child.id).unwrap();
        let parent = parent(&mut fixture);
        if interrupted {
            fixture
                .operation(parent, &change(&waiting, AgentState::Paused))
                .unwrap();
        }
        let through = fixture.store.mailbox_cursor(child.id).unwrap().accepted;
        consume(&mut fixture, child.id, child.branch_id, lease, through);
        let InputAdvance::Finished(ended) = fixture.store.advance_input(lease, true, 9).unwrap()
        else {
            panic!("expected the answer run to end");
        };
        fixture.store.settle_agent_turn(ended.id, 9).unwrap();
        assert!(fixture.store.agent_awaits_answer(child.id).unwrap());
        if interrupted {
            let paused = fixture.store.get_agent(child.id).unwrap();
            assert_eq!(paused.paused_by(), Some(PauseCause::Parent));
            assert!(!candidates(&fixture).contains(&child.id));
            fixture
                .operation(parent, &follow_up(child.id, None))
                .unwrap();
            assert_eq!(resume_notes(&fixture, child.id).len(), 1);
            let work = claim(&mut fixture, child.id, 10).expect("the resumed turn");
            assert_eq!(work.trigger, AgentTurnTrigger::Initial);
            continue;
        }
        let after = fixture.store.get_agent(child.id).unwrap();
        assert_eq!(after, waiting);
        assert_eq!(after.reason.as_deref(), Some("awaiting answer"));
        assert_eq!(waited(&fixture), [true]);
        assert!(candidates(&fixture).contains(&child.id));
        let work = claim(&mut fixture, child.id, 10).expect("the child's work turn");
        assert_eq!(work.trigger, AgentTurnTrigger::DirectoryFree);
    }
}

/// A busy directory starts no answer run where a work turn would not start
/// either, and the mail waits: for a root with an active goal, which the goal
/// controller runs; for a waiting child whose parent failed; and for a root
/// with an outcome the user has not reconciled.
#[test]
fn a_busy_directory_holds_mail_that_could_not_start_work() {
    // A root with an active goal.
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let state = fixture
        .blobs
        .put(b"{}".as_slice(), GOAL_STATE_MEDIA_TYPE, 2)
        .unwrap();
    fixture
        .store
        .execute_goal_operation(&fixture.blobs, CommandId::new(), &"create", 2, |tx| {
            tx.create_goal(
                GoalId::new(),
                root,
                GoalSlot::Active,
                GoalCheckpoint {
                    controller_revision: 1,
                    status: GoalStatusKind::Waiting,
                    wake_at: None,
                    attempt: None,
                    state,
                },
            )?;
            Ok(())
        })
        .unwrap();
    let (child, _, actor) = running(&mut fixture);
    fixture
        .operation(
            actor,
            &send(child.id, root, MailKind::Question, None, "Which file?"),
        )
        .unwrap();
    let held = fixture
        .store
        .try_claim_answer_run(root, "fixture-qwen", PausedRootMail::Hold, 8)
        .unwrap();
    assert!(matches!(held, AgentClaim::Idle), "{held:?}");
    assert_eq!(fixture.store.mailbox_cursor(root).unwrap().consumed, 0);

    // A waiting asker whose parent failed.
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let middle = fixture.spawn(root);
    let middle_run = claim(&mut fixture, middle.id, 5).unwrap().run;
    let AgentCommandResult::Agent(asker) = fixture
        .operation(
            AgentActor::Session {
                id: middle.id,
                lease: middle_run.lease(),
            },
            &child_request(middle.id),
        )
        .unwrap()
        .outcome
        .result
    else {
        panic!("expected agent receipt");
    };
    settle_waiting(
        &mut fixture,
        middle.id,
        &middle_run,
        "awaiting delegated work",
    );
    let asker_run = claim(&mut fixture, asker.id, 6).unwrap().run;
    fixture
        .operation(
            AgentActor::Session {
                id: asker.id,
                lease: asker_run.lease(),
            },
            &send(asker.id, middle.id, MailKind::Question, None, "Which?"),
        )
        .unwrap();
    await_answer(&mut fixture, asker.id, &asker_run);
    let failed_run = claim(&mut fixture, middle.id, 7).unwrap().run;
    run_state(&mut fixture, failed_run.lease(), RunState::Interrupted);
    let failing = fixture.store.get_agent(middle.id).unwrap();
    fixture
        .operation(
            AgentActor::Controller,
            &change(&failing, AgentState::Failed),
        )
        .unwrap();
    fixture.store.settle_agent_turn(failed_run.id, 3).unwrap();
    fixture
        .operation(
            AgentActor::User,
            &send(middle.id, asker.id, MailKind::Update, None, "Hold on."),
        )
        .unwrap();
    let held = fixture
        .store
        .try_claim_answer_run(asker.id, "fixture-qwen", PausedRootMail::Hold, 8)
        .unwrap();
    assert!(matches!(held, AgentClaim::Idle), "{held:?}");
    assert!(claim(&mut fixture, asker.id, 9).is_none());
    assert_eq!(fixture.store.mailbox_cursor(asker.id).unwrap().consumed, 0);

    // A root whose deletion was undone with an outcome still unknown.
    let mut fixture = Fixture::new();
    let (root, branch) = (fixture.root, fixture.branch);
    let lease = fixture.run(root, branch);
    tool_call(
        &mut fixture,
        lease,
        "bash",
        serde_json::json!({"command": "cargo build"}),
        EffectKind::Mutating,
    );
    run_state(&mut fixture, lease, RunState::Blocked);
    let revision = fixture.store.get_session(root).unwrap().metadata_revision;
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::ArchiveSession {
                session_id: root,
                expected_revision: revision,
            }),
            10,
        )
        .unwrap();
    let revision = fixture.store.get_session(root).unwrap().metadata_revision;
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::UnarchiveSession {
                session_id: root,
                expected_revision: revision,
            }),
            11,
        )
        .unwrap();
    assert_eq!(fixture.store.active_run(root).unwrap(), None);
    let (child, _, actor) = running(&mut fixture);
    fixture
        .operation(
            actor,
            &send(child.id, root, MailKind::Question, None, "Which file?"),
        )
        .unwrap();
    let held = fixture
        .store
        .try_claim_answer_run(root, "fixture-qwen", PausedRootMail::Hold, 12)
        .unwrap();
    assert!(matches!(held, AgentClaim::Idle), "{held:?}");
    assert!(claim(&mut fixture, root, 13).is_none());
    assert_eq!(fixture.store.mailbox_cursor(root).unwrap().consumed, 0);
}

/// A restart that interrupts a busy answer run resumes it as it began,
/// whether or not the directory is still busy, and its end still owes the
/// work turn.
#[test]
fn a_busy_answer_run_owes_its_turn_across_a_restart() {
    use quip_store::AgentTurnTrigger;
    for still_busy in [true, false] {
        let mut fixture = Fixture::new();
        no_spacing(&mut fixture);
        let (child, question) = child_awaiting_answer(&mut fixture);
        root_answers(&mut fixture, &child, &question);
        let answering = busy_answer_run(&mut fixture, child.id, 8);
        let waiting = fixture.store.get_agent(child.id).unwrap();
        stage(&mut fixture, &waiting, answering.run.lease());
        fixture.reopen();
        fixture.store.recover_interrupted(10).unwrap();
        let resumed = if still_busy {
            busy_answer_run(&mut fixture, child.id, 11)
        } else {
            claim(&mut fixture, child.id, 11).expect("the resumed answer run")
        };
        assert_eq!(resumed.run.id, answering.run.id);
        assert!(resumed.answer.as_ref().is_some_and(|record| record.busy));
        let lease = resumed.run.lease();
        let through = fixture.store.mailbox_cursor(child.id).unwrap().consumed;
        consume(&mut fixture, child.id, child.branch_id, lease, through);
        let InputAdvance::Finished(ended) = fixture.store.advance_input(lease, true, 12).unwrap()
        else {
            panic!("expected the answer run to end");
        };
        fixture.store.settle_agent_turn(ended.id, 12).unwrap();
        assert_eq!(fixture.store.get_agent(child.id).unwrap(), waiting);
        let work = claim(&mut fixture, child.id, 13).expect("the child's work turn");
        assert_eq!(work.trigger, AgentTurnTrigger::DirectoryFree);
    }
}

/// A new user turn replaces neither a coordinated agent's paused turn nor a
/// root's turn that an answer run left unfinished: guidance reaches the agent
/// through its mail, and the answer run resumes as it began.
#[test]
fn a_new_turn_replaces_no_agent_turn_and_no_unfinished_answer_run() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let replace = |fixture: &mut Fixture, run: &Run| {
        let session = fixture.store.get_session(run.session_id).unwrap();
        let before = fixture.store.last_event_sequence().unwrap();
        let refused = fixture.store.execute(
            &CommandRequest::new(Command::BeginTurn {
                id: RunId::new(),
                session_id: session.id,
                branch_id: run.branch_id,
                expected_revision: fixture
                    .store
                    .get_branch(run.branch_id)
                    .unwrap()
                    .context_revision,
                user_node_id: NodeId::new(),
                message: Message::text(Role::User, "Start over"),
                from_queue: None,
                supersede: Some(run.lease()),
            }),
            20,
        );
        assert_eq!(fixture.store.last_event_sequence().unwrap(), before);
        assert_eq!(&fixture.store.get_run(run.id).unwrap(), run);
        match refused {
            Err(StoreError::Conflict(message)) => message,
            other => panic!("expected a conflict, got {other:?}"),
        }
    };

    let (_, child_lease, _) = running(&mut fixture);
    run_state(&mut fixture, child_lease, RunState::Paused);
    let paused_child = fixture.store.get_run(child_lease.run_id).unwrap();
    assert!(replace(&mut fixture, &paused_child).contains("coordinated agent"));

    // The root's paused turn answers a question in an answer run.
    let (asker, _, actor) = running(&mut fixture);
    let root_lease = fixture.run(root, fixture.branch);
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::RequestRunPause { lease: root_lease }),
            8,
        )
        .unwrap();
    fixture
        .operation(
            actor,
            &send(asker.id, root, MailKind::Question, None, "While paused?"),
        )
        .unwrap();
    run_state(&mut fixture, root_lease, RunState::Paused);
    let AgentClaim::Started(answer) = fixture
        .store
        .try_claim_agent_turn_with(root, "fixture-qwen", PausedRootMail::OneTurn, 10)
        .unwrap()
    else {
        panic!("expected an answer run");
    };
    assert_eq!(answer.run.id, root_lease.run_id);
    // A restart leaves the answer run interrupted, to resume as it began.
    run_state(&mut fixture, answer.run.lease(), RunState::Interrupted);
    let interrupted = fixture.store.get_run(root_lease.run_id).unwrap();
    assert!(replace(&mut fixture, &interrupted).contains("answering an agent's mail"));
}

#[test]
fn only_the_scheduler_can_resume_an_interrupted_borrowed_answer() {
    let (mut fixture, lease, _) = root_answer_with_steering();
    run_state(&mut fixture, lease, RunState::Interrupted);
    let stopped = fixture.store.get_run(lease.run_id).unwrap();
    let request = CommandRequest::new(Command::ResumeRun {
        run_id: stopped.id,
        expected_epoch: stopped.epoch,
    });
    let result = fixture.store.execute(&request, 12);
    assert!(
        matches!(result, Err(StoreError::Conflict(ref message)) if message.contains("answer")),
        "{result:?}"
    );
    assert_eq!(fixture.store.get_run(lease.run_id).unwrap(), stopped);
    let AgentClaim::Started(answer) = fixture
        .store
        .try_claim_agent_turn_with(fixture.root, "fixture-qwen", PausedRootMail::OneTurn, 13)
        .unwrap()
    else {
        panic!("expected the scheduler to recover the answer")
    };
    assert_eq!(answer.run.id, stopped.id);
    assert_eq!(answer.answer.unwrap().epoch, Some(answer.run.epoch));
    assert_eq!(
        fixture
            .store
            .queued_inputs(fixture.root, fixture.branch)
            .unwrap()
            .len(),
        1
    );
}
