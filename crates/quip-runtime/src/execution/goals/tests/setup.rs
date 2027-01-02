//! A refused setup with a first-dispatch question must preserve both
//! the child's original work and the waiting goal's dependency.

use super::*;
use quip_store::{AgentSetupFailure, AgentTurnTrigger, MailView};

const VIEW: MailView = MailView::running(PausedRootMail::Hold);

#[derive(Clone, Copy)]
enum Wait {
    Implicit,
    Child,
    Answer,
}

fn apply(f: &mut Fixture, actor: AgentActor, command: AgentCommand) {
    f.store
        .execute_agent(
            &AgentRequest {
                id: CommandId::new(),
                command,
            },
            actor,
            &quip_store::AgentPolicy::new("fixture-qwen".into()),
            &f.blobs,
            crate::now_ms(),
        )
        .unwrap();
}

fn register(f: &mut Fixture, lease: RunLease, wait: AgentWait) {
    let id = ToolInvocationId::new();
    f.execute(Command::PrepareTool {
        lease,
        id,
        call_id: id.to_string(),
        name: "agent_wait".into(),
        arguments: serde_json::to_value(wait).unwrap(),
        effect: EffectKind::ReadOnly,
    });
    f.execute(Command::StartTool { lease, id });
    assert!(
        f.store
            .register_agent_wait(lease, id, &wait, crate::now_ms())
            .unwrap()
    );
    f.execute(Command::SettleTool {
        lease,
        id,
        outcome: ToolOutcome {
            content: vec![ContentBlock::text("Waiting.")],
            is_error: false,
            structured_content: serde_json::Value::Null,
        },
    });
}

fn question(f: &mut Fixture, from: SessionId, to: SessionId, actor: AgentActor) -> MailId {
    let id = MailId::new();
    apply(
        f,
        actor,
        AgentCommand::SendMail(Box::new(AgentMail {
            id,
            from,
            to,
            reply_to: None,
            kind: MailKind::Question,
            body: "Private fixture question".into(),
            attachments: Vec::new(),
        })),
    );
    id
}

fn finish(f: &mut Fixture, run: &Run, text: &str) {
    f.execute(Command::AppendNode {
        session_id: f.session,
        branch_id: run.branch_id,
        expected_revision: f.store.get_branch(run.branch_id).unwrap().context_revision,
        id: NodeId::new(),
        payload: NodePayload::Message(Message::text(Role::Assistant, text)),
        lease: Some(run.lease()),
        consume_mail: None,
    });
    f.execute(Command::SetRunState {
        lease: run.lease(),
        state: RunState::Completed,
        reason: None,
    });
    f.settle(run, true);
}

fn waiting(wait: Wait) -> (Fixture, SessionId) {
    let mut f = Fixture::new();
    let cwd = f._directory.path();
    f.store = Store::open(cwd.join("journal.sqlite3")).unwrap();
    (f.session, f.goal) = create_goal(&mut f.store, &f.blobs, cwd);
    let parent = f.session;
    let run = f.claim();
    let lease = run.lease();
    // An explicit question can go to an agent the goal did not spawn.
    let actor = match wait {
        Wait::Answer => AgentActor::User,
        _ => AgentActor::Session { id: parent, lease },
    };
    let child = f.spawn_as(AgentPermissions::FULL, actor);
    let correlation_id = question(
        &mut f,
        parent,
        child,
        AgentActor::Session { id: parent, lease },
    );
    let registration = match wait {
        Wait::Implicit => None,
        Wait::Child => Some(AgentWait::Child {
            agent_id: child,
            timeout_seconds: None,
        }),
        Wait::Answer => Some(AgentWait::Answer {
            correlation_id,
            timeout_seconds: None,
        }),
    };
    if let Some(wait) = registration {
        register(&mut f, lease, wait);
        finish(&mut f, &run, "Waiting for the result.");
    } else {
        finish(
            &mut f,
            &run,
            "```quip-goal\n{\"revision\":1,\"criteria\":{\"1\":{\"assessment\":\"Done\"}}}\n```",
        );
    }
    assert_eq!(f.view().record.checkpoint.status, GoalStatusKind::Waiting);
    assert_eq!(f.store.agent_wait(parent).unwrap(), registration);
    assert_eq!(f.store.next_goal_wake().unwrap(), None);
    (f, child)
}

fn pending(f: &mut Fixture, child: SessionId) -> Option<SetupReport> {
    let metadata = f.store.get_session(child).unwrap().metadata_revision;
    let record = f.store.get_agent(child).unwrap();
    match f
        .store
        .agent_setup_failed(&record, VIEW, crate::now_ms())
        .unwrap()
    {
        AgentSetupFailure::WaitingGoal(receipt) => {
            SetupReport::pending(&f.store, &f.blobs, record, metadata, receipt).unwrap()
        }
        AgentSetupFailure::Held => None,
        other => panic!("unexpected setup outcome {other:?}"),
    }
}

fn claim_report(f: &mut Fixture, report: &SetupReport) -> Option<GoalClaim> {
    let parent = f.store.get_session(f.session).unwrap();
    report.claim(&mut f.store, &f.blobs, &parent, VIEW).unwrap()
}

#[test]
fn held_setup_wakes_only_the_goal_once_and_preserves_the_child() {
    for wait in [Wait::Child, Wait::Implicit, Wait::Answer] {
        let (mut f, child) = waiting(wait);
        let original = f.store.get_agent(child).unwrap();
        let before = f.store.mailbox_cursor(child).unwrap();
        let inbox = f.store.mailbox_cursor(f.session).unwrap();
        let first = f.view();
        let report = pending(&mut f, child).unwrap();
        let (run, turn, trigger) = claim_report(&mut f, &report).unwrap();
        assert_eq!(turn.id, f.goal);
        assert!(trigger.is_none());
        assert!(
            turn.prompt
                .contains(&format!("Turn setup failed for agent {child}"))
        );
        assert!(!turn.prompt.contains("Private fixture question"));
        assert_eq!(
            f.view().record.checkpoint.attempt.unwrap().lease,
            run.lease()
        );
        finish(&mut f, &run, "I'm still waiting.");
        let waiting = f.view();
        assert_eq!(waiting.record.checkpoint.status, GoalStatusKind::Waiting);
        let reason = waiting.reason.unwrap();
        assert!(reason.starts_with(&first.reason.unwrap()));
        assert!(reason.contains(&format!("Turn setup failed for agent {child}")));
        assert_eq!(waiting.work_items[0].consecutive_unchanged, 0);
        drop(f.store);
        f.store = Store::open(f._directory.path().join("journal.sqlite3")).unwrap();
        let notice = f
            .store
            .goal_revision(f.goal, first.record.revision + 1)
            .unwrap()
            .detail
            .unwrap();
        let audit: serde_json::Value =
            serde_json::from_reader(f.blobs.open_reader(&notice).unwrap()).unwrap();
        assert_eq!(audit["child_setup"], report.reason());
        assert!(pending(&mut f, child).is_none());
        assert_eq!(f.view().record, waiting.record);
        assert_eq!(f.store.next_goal_wake().unwrap(), None);
        assert_eq!(f.store.mailbox_cursor(f.session).unwrap(), inbox);
        assert_eq!(f.store.mailbox_cursor(child).unwrap(), before);
        assert_eq!(f.store.get_agent(child).unwrap(), original);
        assert!(
            f.store
                .claim_agent_turn(child, "fixture-qwen", crate::now_ms())
                .unwrap()
                .is_some()
        );
    }
}

#[test]
fn clearing_a_goal_between_setup_and_claim_leaves_no_ordinary_wake() {
    let (mut f, child) = waiting(Wait::Child);
    let report = pending(&mut f, child).unwrap();
    f.control(
        GoalUserCommand::Cancel {
            target: target(&f.view()),
        },
        true,
    );
    assert!(claim_report(&mut f, &report).is_none());
    drop(f.store);
    f.store = Store::open(f._directory.path().join("journal.sqlite3")).unwrap();
    assert!(!f.store.agent_wake_pending(f.session).unwrap());
    assert!(
        f.store
            .claim_agent_turn(f.session, "fixture-qwen", crate::now_ms())
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_changed_dependency_or_existing_wake_supersedes_a_setup_report() {
    let (mut f, child) = waiting(Wait::Answer);
    let report = pending(&mut f, child).unwrap();
    let parent = f.session;
    let other = f.spawn(AgentPermissions::FULL);
    question(&mut f, parent, other, AgentActor::User);
    assert!(pending(&mut f, other).is_none());
    question(&mut f, child, parent, AgentActor::User);
    assert!(claim_report(&mut f, &report).is_none());
    assert!(f.store.agent_wake_pending(parent).unwrap());

    let (mut f, child) = waiting(Wait::Implicit);
    let report = pending(&mut f, child).unwrap();
    f.control(
        GoalUserCommand::Pause {
            target: target(&f.view()),
        },
        true,
    );
    assert!(pending(&mut f, child).is_none());
    f.control(
        GoalUserCommand::Resume {
            target: target(&f.view()),
            retry_item: None,
        },
        true,
    );
    assert!(claim_report(&mut f, &report).is_none());
    let report = pending(&mut f, child).unwrap();
    f.execute(Command::RefreshSessionEnvironment {
        session_id: child,
        expected_revision: f.store.get_session(child).unwrap().metadata_revision,
        environment: EnvironmentId::new(),
        cwd: None,
        descendants: false,
    });
    assert!(claim_report(&mut f, &report).is_none());
    let report = pending(&mut f, child).unwrap();
    f.store
        .claim_agent_turn(child, "fixture-qwen", crate::now_ms())
        .unwrap()
        .unwrap();
    assert!(claim_report(&mut f, &report).is_none());
    assert_eq!(f.view().record.checkpoint.status, GoalStatusKind::Waiting);
}

#[test]
fn parent_pause_and_resume_cannot_rearm_the_same_failed_setup() {
    let (mut f, child) = waiting(Wait::Child);
    let original = f.store.get_agent(child).unwrap();
    let read = f.store.mailbox_cursor(child).unwrap().read;
    let wait = f.store.agent_wait(f.session).unwrap();
    let report = pending(&mut f, child).unwrap();
    let (run, _, _) = claim_report(&mut f, &report).unwrap();
    for command in [
        AgentCommand::Update {
            id: child,
            expected_revision: original.revision,
            state: AgentState::Paused,
            reason: Some("Retry setup".into()),
            result: None,
        },
        AgentCommand::FollowUp {
            id: child,
            mail: None,
        },
    ] {
        let actor = AgentActor::Session {
            id: f.session,
            lease: run.lease(),
        };
        apply(&mut f, actor, command);
    }
    finish(&mut f, &run, "Still waiting for the result.");
    drop(f.store);
    f.store = Store::open(f._directory.path().join("journal.sqlite3")).unwrap();
    let resumed = f.store.get_agent(child).unwrap();
    assert_ne!(resumed.revision, original.revision);
    assert_eq!(resumed.assignment_event, original.assignment_event);
    assert_eq!(f.store.mailbox_cursor(child).unwrap().read, read);
    assert_eq!(f.store.agent_wait(f.session).unwrap(), wait);
    assert_eq!(f.view().record.checkpoint.status, GoalStatusKind::Waiting);
    assert!(pending(&mut f, child).is_none());
    assert_eq!(f.store.next_goal_wake().unwrap(), None);
}

#[test]
fn a_restart_after_a_setup_claim_keeps_one_receipt_without_a_second_wake() {
    let (mut f, child) = waiting(Wait::Child);
    let revision = f.view().record.revision;
    let report = pending(&mut f, child).unwrap();
    let (run, _, _) = claim_report(&mut f, &report).unwrap();
    drop(f.store);
    f.store = Store::open(f._directory.path().join("journal.sqlite3")).unwrap();
    assert_eq!(
        f.store.recover_interrupted(crate::now_ms()).unwrap().len(),
        1
    );
    f.settle(&run, true);
    assert!(f.view().record.checkpoint.attempt.is_none());
    assert!(
        f.view()
            .reason
            .unwrap()
            .contains("Turn setup failed for agent")
    );
    let detail = f
        .store
        .goal_revision(f.goal, revision + 1)
        .unwrap()
        .detail
        .unwrap();
    let audit: serde_json::Value =
        serde_json::from_reader(f.blobs.open_reader(&detail).unwrap()).unwrap();
    assert_eq!(audit["child_setup"], report.reason());
    assert!(
        f.store
            .replay_goal_operation(report.receipt, &report.intent)
            .unwrap()
            .is_some()
    );
    assert!(pending(&mut f, child).is_none());
    assert!(!f.store.agent_wake_pending(f.session).unwrap());
    assert_eq!(f.store.next_goal_wake().unwrap(), None);
}

#[test]
fn a_follow_up_to_a_finished_child_reports_setup_once_to_the_goal_waiting_now() {
    let mut f = Fixture::new();
    let (parent, first) = (f.session, f.goal);
    let run = f.claim();
    let lease = run.lease();
    let child = f.spawn_as(
        AgentPermissions::FULL,
        AgentActor::Session { id: parent, lease },
    );
    let expected_revision = f.store.get_agent(child).unwrap().revision;
    apply(
        &mut f,
        AgentActor::Controller,
        AgentCommand::Update {
            id: child,
            expected_revision,
            state: AgentState::Complete,
            reason: None,
            result: Some(Box::new(AgentResult {
                summary: "Original result.".into(),
                commit: None,
                diff: None,
                checks: vec![],
                changed_paths: vec![],
                unresolved: vec![],
            })),
        },
    );
    let original = f.store.get_agent(child).unwrap();
    assert_eq!(original.parent_goal, Some(first));
    assert_eq!(original.state, AgentState::Complete);
    assert_eq!(
        original.result.as_ref().unwrap().summary,
        "Original result."
    );

    // Consume the completion notice so it cannot wake the next goal.
    let inbox = f.store.mailbox_cursor(parent).unwrap();
    let through = inbox.accepted;
    f.execute(Command::MarkMailDelivered {
        session_id: parent,
        through,
    });
    f.execute(Command::AppendNode {
        session_id: parent,
        branch_id: run.branch_id,
        id: NodeId::new(),
        expected_revision: f.store.get_branch(run.branch_id).unwrap().context_revision,
        payload: NodePayload::Message(Message::text(Role::Assistant, "I read the result.")),
        lease: Some(lease),
        consume_mail: Some(MailConsumption {
            expected_consumed: inbox.consumed,
            through,
        }),
    });
    f.execute(Command::SetRunState {
        lease,
        state: RunState::Completed,
        reason: None,
    });
    f.settle(&run, true);
    f.control(
        GoalUserCommand::Replace {
            target: target(&f.view()),
            spec: GoalSpec {
                objective: "Verify the earlier result.".into(),
                criteria: vec![],
            },
        },
        true,
    );
    f.goal = f.store.active_goal(parent).unwrap().unwrap().id;
    assert_eq!(f.store.get_goal(first).unwrap().slot, GoalSlot::History);

    let run = f.claim();
    let lease = run.lease();
    let correlation_id = MailId::new();
    apply(
        &mut f,
        AgentActor::Session { id: parent, lease },
        AgentCommand::FollowUp {
            id: child,
            mail: Some(Box::new(AgentMail {
                id: correlation_id,
                from: parent,
                to: child,
                reply_to: None,
                kind: MailKind::Question,
                body: "Which checks passed?".into(),
                attachments: vec![],
            })),
        },
    );
    let wait = AgentWait::Answer {
        correlation_id,
        timeout_seconds: None,
    };
    register(&mut f, lease, wait);
    finish(&mut f, &run, "Waiting for the answer.");
    assert_eq!(f.view().record.checkpoint.status, GoalStatusKind::Waiting);
    assert_eq!(f.store.agent_wait(parent).unwrap(), Some(wait));
    assert!(!f.store.agent_wake_pending(parent).unwrap());
    assert!(f.store.agent_wake_pending(child).unwrap());
    assert_eq!(f.store.get_agent(child).unwrap(), original);

    let before = f.store.mailbox_cursor(child).unwrap();
    let report = pending(&mut f, child).expect("the current goal owns the answer wait");
    let (run, turn, trigger) = claim_report(&mut f, &report).unwrap();
    assert_eq!(turn.id, f.goal);
    assert!(trigger.is_none());
    assert!(
        turn.prompt
            .contains(&format!("Turn setup failed for agent {child}"))
    );
    finish(&mut f, &run, "Still waiting for the answer.");
    assert!(pending(&mut f, child).is_none());
    assert_eq!(f.store.agent_wait(parent).unwrap(), Some(wait));
    assert_eq!(f.store.mailbox_cursor(child).unwrap(), before);

    let claim = |f: &mut Fixture| {
        f.store
            .claim_agent_turn(child, "fixture-qwen", crate::now_ms())
            .unwrap()
    };
    let answer = claim(&mut f).unwrap();
    assert!(answer.answer.is_some());
    assert_eq!(
        answer.trigger,
        AgentTurnTrigger::Mailbox {
            sequence: before.accepted,
            mail: Some(correlation_id),
        }
    );
    assert!(claim(&mut f).is_none());
    assert_eq!(f.store.get_agent(child).unwrap(), original);
}

#[test]
fn stopping_a_claimed_setup_report_does_not_leave_an_ordinary_wake() {
    for pause in [true, false] {
        let (mut f, child) = waiting(Wait::Child);
        let report = pending(&mut f, child).unwrap();
        let (run, _, _) = claim_report(&mut f, &report).unwrap();
        let target = target(&f.view());
        let (control, status) = if pause {
            (GoalUserCommand::Pause { target }, GoalStatusKind::Paused)
        } else {
            (
                GoalUserCommand::Cancel { target },
                GoalStatusKind::Cancelled,
            )
        };
        f.control(control, true);
        f.execute(Command::SetRunState {
            lease: run.lease(),
            state: RunState::Paused,
            reason: Some("paused".into()),
        });
        f.settle(&run, true);
        drop(f.store);
        f.store = Store::open(f._directory.path().join("journal.sqlite3")).unwrap();
        assert_eq!(f.view().record.checkpoint.status, status);
        assert!(f.view().record.checkpoint.attempt.is_none());
        assert_eq!(f.store.next_goal_wake().unwrap(), None);
        assert!(claim_report(&mut f, &report).is_none());
        assert!(!f.store.agent_wake_pending(f.session).unwrap());
        assert!(
            f.store
                .claim_agent_turn(f.session, "fixture-qwen", crate::now_ms())
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn engine_loss_during_a_setup_report_preserves_the_exact_dependency() {
    for wait in [Wait::Implicit, Wait::Child, Wait::Answer] {
        for restart in [true, false] {
            let (mut f, child) = waiting(wait);
            let reason = f.view().reason.unwrap();
            let report = pending(&mut f, child).unwrap();
            let (run, _, _) = claim_report(&mut f, &report).unwrap();
            if restart {
                drop(f.store);
                f.store = Store::open(f._directory.path().join("journal.sqlite3")).unwrap();
                assert_eq!(
                    f.store.recover_interrupted(crate::now_ms()).unwrap().len(),
                    1
                );
            } else {
                f.execute(Command::SetRunState {
                    lease: run.lease(),
                    state: RunState::Blocked,
                    reason: Some(ENGINE_DISABLED_RUN_REASON.into()),
                });
            }
            f.settle(&run, false);
            let record = f.view().record;
            wake_engine_goal(&mut f.store, &f.blobs, &record).unwrap();
            let view = f.view();
            assert_eq!(view.record.checkpoint.status, GoalStatusKind::Waiting);
            assert!(view.record.checkpoint.attempt.is_none());
            let after = view.reason.unwrap();
            assert!(after.starts_with(&reason));
            assert!(after.contains("Turn setup failed for agent"));
            assert_eq!(view.work_items[0].consecutive_unchanged, 0);
            assert!(pending(&mut f, child).is_none());
            assert_eq!(f.store.next_goal_wake().unwrap(), None);
        }
    }
}

#[test]
fn engine_restoration_retries_delivered_steering_instead_of_waiting_for_the_child() {
    for (wait, text) in [
        (Wait::Child, "Continue without this child."),
        (Wait::Implicit, "Continue without this child."),
        (Wait::Answer, "Continue without this child."),
        // The parent owes no prose for a direct question, but the engine
        // must still resume the run to let the Observer answer it.
        (Wait::Child, "/observer What did the child find?"),
    ] {
        let (mut f, child) = waiting(wait);
        let report = pending(&mut f, child).unwrap();
        let (mut run, _, _) = claim_report(&mut f, &report).unwrap();
        let id = NodeId::new();
        f.execute(Command::QueueGoalInput {
            session_id: f.session,
            branch_id: run.branch_id,
            goal_id: f.goal,
            input: QueuedInput {
                id,
                kind: QueuedInputKind::Steering,
                text: text.into(),
                expanded: None,
                attachments: vec![],
            },
        });
        assert!(matches!(
            f.store
                .advance_input(run.lease(), false, crate::now_ms())
                .unwrap(),
            quip_store::InputAdvance::Appended
        ));
        assert!(
            f.store
                .queued_inputs(f.session, run.branch_id)
                .unwrap()
                .is_empty()
        );

        // A second loss before a reply resumes the same run under a new lease.
        for _ in 0..2 {
            f.execute(Command::SetRunState {
                lease: run.lease(),
                state: RunState::Blocked,
                reason: Some(ENGINE_DISABLED_RUN_REASON.into()),
            });
            f.settle(&run, false);
            let record = f.view().record;
            wake_engine_goal(&mut f.store, &f.blobs, &record).unwrap();
            assert_eq!(f.view().record.checkpoint.status, GoalStatusKind::Running);
            let resumed = f.claim();
            assert_eq!(resumed.id, run.id);
            assert_ne!(resumed.lease(), run.lease());
            run = resumed;
            assert!(matches!(
                f.store
                    .advance_input(run.lease(), false, crate::now_ms())
                    .unwrap(),
                quip_store::InputAdvance::Empty
            ));
            let history = f.store.read_branch(run.branch_id, None, 100).unwrap();
            assert_eq!(history.iter().filter(|node| node.id == id).count(), 1);
        }
    }
}
