//! Agents paused because their chat cannot run: a missing working directory
//! or an environment snapshot that cannot be used.

use super::*;
use quip_store::{AgentClaim, BindingProblem};

fn missing(path: &str) -> BindingProblem {
    BindingProblem::MissingDirectory { path: path.into() }
}

/// Pause `agent` as the scheduler does, from the record it read.
fn pause(
    fixture: &mut Fixture,
    agent: &AgentRecord,
    problem: &BindingProblem,
) -> Option<AgentRecord> {
    fixture
        .store
        .pause_agent_for_environment(agent.id, agent.revision, problem, 5)
        .unwrap()
}

/// Every status message `from` sent `to`, oldest first.
fn notices(fixture: &Fixture, from: SessionId, to: SessionId) -> Vec<(MailEvent, String)> {
    fixture
        .store
        .read_agent_inbox(to, 0, 64)
        .unwrap()
        .into_iter()
        .filter(|envelope| {
            envelope.item.mail.from == from && envelope.item.mail.kind == MailKind::Status
        })
        .map(|envelope| {
            (
                envelope.context.and_then(|context| context.event).unwrap(),
                envelope.item.mail.body,
            )
        })
        .collect()
}

const PAUSED: MailEvent = MailEvent::Paused {
    cause: PauseCause::Environment,
};

#[test]
fn an_environment_pause_ranks_with_quips_own_and_round_trips() {
    assert_eq!(PauseCause::Environment.rank(), PauseCause::System.rank());
    assert_eq!(
        PauseCause::Environment.max(PauseCause::User),
        PauseCause::User
    );
    assert_eq!(
        PauseCause::Environment.max(PauseCause::Parent),
        PauseCause::Parent
    );
    assert_eq!(
        PauseCause::Ancestor.max(PauseCause::Environment),
        PauseCause::Environment
    );
    let cause = PauseCause::Environment;
    assert_eq!(PauseCause::from_pause_reason(cause.as_str()), Some(cause));
    assert_eq!(serde_json::to_string(&cause).unwrap(), r#""environment""#);
    // A build that predates the cause reads it as one it does not know,
    // which counts as the user's pause.
    assert_eq!(
        serde_json::from_str::<PauseCause>(r#""later_cause""#).unwrap(),
        PauseCause::Unknown
    );
}

#[test]
fn a_pending_agent_whose_directory_is_gone_pauses_and_its_parent_hears_the_fix_once() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let paused = pause(&mut fixture, &child, &missing("/tmp")).expect("a pause");
    assert_eq!(paused.state, AgentState::Paused);
    assert_eq!(paused.paused_by(), Some(PauseCause::Environment));
    assert_eq!(
        paused.reason.as_deref(),
        Some("working directory missing: /tmp")
    );
    assert_eq!(fixture.store.get_agent(child.id).unwrap(), paused);
    assert_eq!(
        fixture.store.environment_paused_agents(None, 10).unwrap(),
        [child.id]
    );

    let sent = notices(&fixture, child.id, root);
    assert_eq!(sent.len(), 1, "{sent:?}");
    let (event, body) = &sent[0];
    assert_eq!(event, &PAUSED);
    assert_eq!(
        body,
        &format!(
            "Research child is paused: its working directory /tmp does not exist. Run `quip session refresh-env {} --cwd DIR`, or resume the root chat in the TUI and choose a directory; it resumes on its own after the fix.",
            child.id
        )
    );
    // The notice needs the parent's attention: it wakes the idle root.
    assert!(
        fixture
            .store
            .agent_candidates(None, 10)
            .unwrap()
            .contains(&root)
    );

    // The scheduler finding the same problem again, or reading a stale
    // record, changes nothing and sends nothing.
    assert_eq!(pause(&mut fixture, &paused, &missing("/tmp")), None);
    assert_eq!(pause(&mut fixture, &child, &missing("/elsewhere")), None);
    assert_eq!(fixture.store.get_agent(child.id).unwrap(), paused);
    assert_eq!(notices(&fixture, child.id, root).len(), 1);
}

/// A child of the fixture's root that works in a worktree at `directory`.
fn worktree_child(fixture: &mut Fixture, directory: &str) -> AgentRecord {
    let mut request = child_request(fixture.root);
    let AgentCommand::Spawn(spawn) = &mut request.command else {
        unreachable!("a spawn request")
    };
    spawn.name = "Worktree child".into();
    spawn.workspace = AgentWorkspace::Worktree {
        directory: directory.into(),
        branch: "quip/worktree-child".into(),
        base_commit: "a".repeat(40),
    };
    let AgentCommandResult::Agent(agent) = fixture
        .operation(AgentActor::User, &request)
        .unwrap()
        .outcome
        .result
    else {
        panic!("expected the agent");
    };
    *agent
}

#[test]
fn a_notice_names_the_root_chats_fix_only_when_it_reaches_the_agent() {
    let mut fixture = Fixture::new();
    let root = fixture.root;

    // A directory chosen in the root chat moves only descendants that share
    // its stored directory, so a worktree child hears only its own fix.
    let worktree = worktree_child(&mut fixture, "/tmp/worktree");
    pause(&mut fixture, &worktree, &missing("/tmp/worktree")).unwrap();
    assert_eq!(
        notices(&fixture, worktree.id, root)[0].1,
        format!(
            "Worktree child is paused: its working directory /tmp/worktree does not exist. Run `quip session refresh-env {} --cwd DIR`; it resumes on its own after the fix.",
            worktree.id
        )
    );

    // The root asks for a directory only when its own is missing, so a
    // shared child whose override alone is gone hears only its own fix too.
    let shared = fixture.spawn(root);
    pause(&mut fixture, &shared, &missing("/gone")).unwrap();
    assert_eq!(
        notices(&fixture, shared.id, root)[0].1,
        format!(
            "Research child is paused: its working directory /gone does not exist. Run `quip session refresh-env {} --cwd DIR`; it resumes on its own after the fix.",
            shared.id
        )
    );

    // A refresh of the root rebinds only descendants that share its
    // snapshot, so a child with a snapshot of its own hears only its own fix.
    let own = fixture.spawn(root);
    let expected_revision = fixture.store.get_session(own.id).unwrap().metadata_revision;
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::RefreshSessionEnvironment {
                session_id: own.id,
                expected_revision,
                environment: EnvironmentId::new(),
                cwd: None,
                descendants: false,
            }),
            3,
        )
        .unwrap();
    let own = fixture.store.get_agent(own.id).unwrap();
    let snapshot = BindingProblem::Environment(EnvironmentProblem::InvalidShell);
    pause(&mut fixture, &own, &snapshot).unwrap();
    assert_eq!(
        notices(&fixture, own.id, root)[0].1,
        format!(
            "Research child is paused: its environment snapshot's SHELL is not an existing absolute file. Run `quip session refresh-env {}` from a terminal with a valid SHELL; it resumes on its own after the fix.",
            own.id
        )
    );

    // A child that shares the root's snapshot hears the root chat's fix
    // first.
    let inherited = fixture.spawn(root);
    assert_eq!(
        fixture.store.get_session(inherited.id).unwrap().environment,
        Some(fixture.environment)
    );
    pause(&mut fixture, &inherited, &snapshot).unwrap();
    assert_eq!(
        notices(&fixture, inherited.id, root)[0].1,
        format!(
            "Research child is paused: its environment snapshot's SHELL is not an existing absolute file. Run /env refresh in the root chat in the TUI, or `quip session refresh-env {}` from a terminal with a valid SHELL; it resumes on its own after the fix.",
            inherited.id
        )
    );
}

#[test]
fn a_problem_that_changes_takes_a_new_reason_and_one_new_notice() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let paused = pause(&mut fixture, &child, &missing("/gone")).unwrap();
    let snapshot = BindingProblem::Environment(EnvironmentProblem::Missing);
    let changed = pause(&mut fixture, &paused, &snapshot).expect("a new reason");
    assert_eq!(
        changed.reason.as_deref(),
        Some("environment snapshot missing")
    );
    assert_eq!(changed.paused_by(), Some(PauseCause::Environment));
    let shell = BindingProblem::Environment(EnvironmentProblem::InvalidShell);
    let again = pause(&mut fixture, &changed, &shell).unwrap();
    assert_eq!(
        again.reason.as_deref(),
        Some("environment snapshot SHELL invalid")
    );
    let sent = notices(&fixture, child.id, root);
    assert_eq!(sent.len(), 3, "{sent:?}");
    assert!(sent.iter().all(|(event, _)| event == &PAUSED));
    assert_eq!(
        sent[1].1,
        format!(
            "Research child is paused: its environment snapshot is missing. Run /env refresh in the root chat in the TUI, or `quip session refresh-env {}`; it resumes on its own after the fix.",
            child.id
        )
    );
    assert!(
        sent[2].1.contains(&format!(
            "`quip session refresh-env {}` from a terminal with a valid SHELL;",
            child.id
        )),
        "{}",
        sent[2].1
    );
}

#[test]
fn an_environment_pause_never_replaces_another_pause_or_stops_an_executing_turn() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let problem = missing("/gone");

    // The user's pause stays the user's.
    let child = fixture.spawn(root);
    let user = fixture
        .operation(AgentActor::User, &change(&child, AgentState::Paused))
        .unwrap();
    let AgentCommandResult::Agent(user) = user.outcome.result else {
        panic!("expected the agent");
    };
    assert_eq!(pause(&mut fixture, &user, &problem), None);
    assert_eq!(
        fixture.store.get_agent(child.id).unwrap().paused_by(),
        Some(PauseCause::User)
    );

    // A cancelled agent is finished.
    let cancelled = fixture.spawn(root);
    let AgentCommandResult::Agent(cancelled) = fixture
        .operation(AgentActor::User, &change(&cancelled, AgentState::Cancelled))
        .unwrap()
        .outcome
        .result
    else {
        panic!("expected the agent");
    };
    assert_eq!(pause(&mut fixture, &cancelled, &problem), None);

    // A turn that executes is paused at its boundary by other means.
    let running = fixture.spawn(root);
    fixture.run_agent(&running);
    let running = fixture.store.get_agent(running.id).unwrap();
    assert_eq!(pause(&mut fixture, &running, &problem), None);
    assert!(
        fixture
            .store
            .environment_paused_agents(None, 10)
            .unwrap()
            .is_empty()
    );

    // The user's pause of an agent paused for its environment outranks it.
    let pending = fixture.spawn(root);
    let paused = pause(&mut fixture, &pending, &problem).unwrap();
    fixture
        .operation(AgentActor::User, &change(&paused, AgentState::Paused))
        .unwrap();
    assert_eq!(
        fixture.store.get_agent(pending.id).unwrap().paused_by(),
        Some(PauseCause::User)
    );
}

#[test]
fn environment_repair_waits_for_a_free_child_slot() {
    let mut f = Fixture::new();
    f.policy.root_fan_out = Some(NonZeroU16::MIN);
    let child = f.spawn(f.root);
    let paused = pause(&mut f, &child, &missing("/gone")).unwrap();
    let next = f.spawn(f.root);
    let retry = |f: &mut Fixture| {
        f.store
            .resume_agent_after_environment_with_policy(child.id, &f.policy, 8)
    };
    assert!(matches!(retry(&mut f), Err(StoreError::Busy(_))));
    assert_eq!(f.store.get_agent(child.id).unwrap(), paused);
    f.operation(AgentActor::User, &change(&next, AgentState::Cancelled))
        .unwrap();
    assert_eq!(retry(&mut f).unwrap().unwrap().state, AgentState::Pending);
    assert_eq!(f.room(f.root), 0);
}

#[test]
fn an_agent_paused_for_its_environment_resumes_pending_and_reads_why() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let paused = pause(&mut fixture, &child, &missing("/gone")).unwrap();
    let resumed = fixture
        .store
        .resume_agent_after_environment(child.id, 6)
        .unwrap()
        .expect("a resume");
    assert_eq!(resumed.state, AgentState::Pending);
    assert_eq!((resumed.reason, resumed.pause_cause), (None, None));
    assert!(resumed.revision > paused.revision);
    assert!(
        fixture
            .store
            .environment_paused_agents(None, 10)
            .unwrap()
            .is_empty()
    );
    // Its next turn reads that its pause ended, in a quiet note to itself.
    let note = fixture
        .store
        .read_agent_inbox(child.id, 0, 64)
        .unwrap()
        .into_iter()
        .find(|envelope| envelope.item.mail.from == child.id)
        .expect("a note");
    assert_eq!(
        note.context
            .as_ref()
            .and_then(|context| context.event.clone()),
        Some(MailEvent::Resumed { by_user: false })
    );
    assert!(note.context.unwrap().quiet);
    assert_eq!(
        note.item.mail.body,
        "Your working directory and environment snapshot can be used again, so you are resumed. Continue your assignment."
    );
    // Only the pause notice reached the parent.
    assert_eq!(notices(&fixture, child.id, root).len(), 1);
    // A second resume, or one of an agent paused for another reason,
    // changes nothing.
    assert_eq!(
        fixture
            .store
            .resume_agent_after_environment(child.id, 7)
            .unwrap(),
        None
    );
    let other = fixture.spawn(root);
    fixture
        .operation(AgentActor::User, &change(&other, AgentState::Paused))
        .unwrap();
    assert_eq!(
        fixture
            .store
            .resume_agent_after_environment(other.id, 7)
            .unwrap(),
        None
    );
}

#[test]
fn an_agent_whose_chat_can_run_again_under_a_paused_root_stays_paused_with_it() {
    let mut fixture = Fixture::new();
    let (root, branch) = (fixture.root, fixture.branch);
    let child = fixture.spawn(root);
    pause(&mut fixture, &child, &missing("/gone")).unwrap();
    let lease = fixture.run(root, branch);
    fixture
        .store
        .execute(&CommandRequest::new(Command::RequestRunPause { lease }), 6)
        .unwrap();
    let resumed = fixture
        .store
        .resume_agent_after_environment(child.id, 7)
        .unwrap()
        .expect("only the root's pause is left");
    assert_eq!(resumed.state, AgentState::Paused);
    assert_eq!(resumed.paused_by(), Some(PauseCause::Ancestor));
    assert_eq!(resumed.reason, None);
}

#[test]
fn an_agent_left_paused_by_a_resumed_root_pauses_when_its_chat_cannot_run() {
    let mut fixture = Fixture::new();
    let (root, branch) = (fixture.root, fixture.branch);
    let child = fixture.spawn(root);
    let problem = missing("/tmp");
    pause(&mut fixture, &child, &problem).unwrap();
    let lease = fixture.run(root, branch);
    fixture
        .store
        .execute(&CommandRequest::new(Command::RequestRunPause { lease }), 6)
        .unwrap();
    let under_root = fixture
        .store
        .resume_agent_after_environment(child.id, 7)
        .unwrap()
        .unwrap();
    assert_eq!(under_root.paused_by(), Some(PauseCause::Ancestor));

    // While the root stays paused the child stays paused with it, and its
    // parent hears nothing new.
    assert_eq!(pause(&mut fixture, &under_root, &problem), None);
    assert_eq!(notices(&fixture, child.id, root).len(), 1);

    // Once the root resumes, the child waits for its next claim like a
    // pending agent: a directory that is gone again pauses it for that, and
    // its parent hears the fix.
    run_state(&mut fixture, lease, RunState::Paused);
    let paused_root = fixture.store.get_run(lease.run_id).unwrap();
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::ResumeRun {
                run_id: paused_root.id,
                expected_epoch: paused_root.epoch,
            }),
            10,
        )
        .unwrap();
    assert!(
        fixture
            .store
            .agent_candidates(None, 10)
            .unwrap()
            .contains(&child.id)
    );
    let paused = pause(&mut fixture, &under_root, &problem).expect("a pause");
    assert_eq!(paused.paused_by(), Some(PauseCause::Environment));
    assert_eq!(
        paused.reason.as_deref(),
        Some("working directory missing: /tmp")
    );
    assert_eq!(
        fixture.store.environment_paused_agents(None, 10).unwrap(),
        [child.id]
    );
    let sent = notices(&fixture, child.id, root);
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent[1].0, PAUSED);
}

#[test]
fn mail_to_an_agent_paused_for_its_environment_waits_for_its_resume() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    pause(&mut fixture, &child, &missing("/gone")).unwrap();
    let question = accepted(
        fixture
            .operation(
                AgentActor::User,
                &send(root, child.id, MailKind::Question, None, "Still there?"),
            )
            .unwrap(),
    );
    let delivery = question.delivery.expect("a decision");
    assert_eq!(delivery.decision, DeliveryDecision::Queued);
    assert_eq!(
        delivery.text,
        "Sent. Research child is paused until its working directory and environment snapshot can be used, and reads this when it resumes."
    );
    // It answers no mail in one turn while its chat cannot run.
    assert_eq!(
        fixture
            .store
            .try_claim_agent_turn(child.id, "fixture-qwen", 8)
            .unwrap(),
        AgentClaim::Idle
    );
    // Once resumed, the question starts its work turn.
    fixture
        .store
        .resume_agent_after_environment(child.id, 9)
        .unwrap()
        .unwrap();
    let AgentClaim::Started(claim) = fixture
        .store
        .try_claim_agent_turn(child.id, "fixture-qwen", 10)
        .unwrap()
    else {
        panic!("expected the resumed work turn");
    };
    assert!(claim.answer.is_none());
    assert!(matches!(
        claim.trigger,
        AgentTurnTrigger::Mailbox { mail: Some(id), .. } if id == question.item.mail.id
    ));
    assert_eq!(
        fixture.store.get_agent(child.id).unwrap().state,
        AgentState::Running
    );
}

#[test]
fn a_reason_names_the_problem_kind_and_a_missing_directory_by_its_override() {
    let session_id = SessionId::new();
    let detail = ErrorDetail::MissingWorkingDirectory {
        session_id,
        cwd: "/stored".into(),
        cwd_override: Some("/override".into()),
    };
    let problem = BindingProblem::from_detail(&detail).unwrap();
    assert_eq!(problem, missing("/override"));
    assert_eq!(problem.kind(), "working directory missing");
    assert_eq!(problem.reason(), "working directory missing: /override");
    let stored = ErrorDetail::MissingWorkingDirectory {
        session_id,
        cwd: "/stored".into(),
        cwd_override: None,
    };
    assert_eq!(
        BindingProblem::from_detail(&stored),
        Some(missing("/stored"))
    );
    let snapshot = ErrorDetail::EnvironmentUnavailable {
        session_id,
        environment: None,
        problem: EnvironmentProblem::NotBound,
    };
    let problem = BindingProblem::from_detail(&snapshot).unwrap();
    assert_eq!(problem.reason(), "environment snapshot not bound");
    assert_eq!(BindingProblem::from_detail(&ErrorDetail::Unknown), None);
    // A path longer than a record's reason is cut on a character boundary.
    let long = format!("/{}", "é".repeat(AGENT_REASON_BYTES));
    let reason = missing(&long).reason();
    assert!(reason.len() <= AGENT_REASON_BYTES);
    assert!(reason.starts_with("working directory missing: /é"));
}
