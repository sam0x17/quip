use super::*;

fn worktree_child(f: &mut Fixture) -> AgentRecord {
    let mut request = child_request(f.root);
    let AgentCommand::Spawn(spec) = &mut request.command else {
        unreachable!()
    };
    spec.workspace = AgentWorkspace::Worktree {
        directory: "/state/worktrees/review".into(),
        branch: "quip/review".into(),
        base_commit: "a".repeat(40),
    };
    let child = spec.id;
    f.operation(AgentActor::User, &request).unwrap();
    f.store.get_agent(child).unwrap()
}

/// A blocked goal hides a wait left by an ordinary chat turn. Reading the
/// child's report in a one-turn answer must not trigger another work turn
/// when the user clears the goal, even if the chat has been reopened.
#[test]
fn clearing_a_blocked_goal_does_not_revive_a_resolved_chat_wait() {
    #[derive(Clone, Copy, PartialEq)]
    enum Case {
        Answered,
        CancelledQuestion,
        CompletedQuestion,
        FailedQuestion,
        CancelledAfterRedirect,
        StagedAfterRedirect,
        StagedQuestion,
        LegacyQuestion,
        Legacy,
        LegacyMoved,
        BeforeAssignments,
        Staged,
        StagedMoved,
        Live,
        Expired,
    }
    for case in [
        Case::Answered,
        Case::CancelledQuestion,
        Case::CompletedQuestion,
        Case::FailedQuestion,
        Case::CancelledAfterRedirect,
        Case::StagedAfterRedirect,
        Case::StagedQuestion,
        Case::LegacyQuestion,
        Case::Legacy,
        Case::LegacyMoved,
        Case::BeforeAssignments,
        Case::Staged,
        Case::StagedMoved,
        Case::Live,
        Case::Expired,
    ] {
        let legacy = matches!(
            case,
            Case::Legacy | Case::LegacyMoved | Case::BeforeAssignments | Case::LegacyQuestion
        );
        let moved = matches!(
            case,
            Case::LegacyMoved | Case::StagedMoved | Case::BeforeAssignments
        );
        let staged = matches!(
            case,
            Case::Staged | Case::StagedMoved | Case::StagedQuestion | Case::StagedAfterRedirect
        );
        let answered = legacy
            || matches!(
                case,
                Case::Answered
                    | Case::CancelledQuestion
                    | Case::CompletedQuestion
                    | Case::FailedQuestion
                    | Case::CancelledAfterRedirect
            );
        let redirected = matches!(
            case,
            Case::CancelledAfterRedirect | Case::StagedAfterRedirect
        );
        let question = redirected
            || matches!(
                case,
                Case::CancelledQuestion
                    | Case::CompletedQuestion
                    | Case::FailedQuestion
                    | Case::StagedQuestion
                    | Case::LegacyQuestion
            );
        let mut f = Fixture::new();
        let id = GoalId::new();
        let root = f.root;
        let child = if moved {
            worktree_child(&mut f)
        } else {
            f.spawn(root)
        };
        if case == Case::BeforeAssignments {
            // The worktree existed before records had assignment boundaries.
            let c = rusqlite::Connection::open(&f.path).unwrap();
            assert_eq!(c.execute(
                "UPDATE agents SET record=json_remove(record, '$.assignment_event') WHERE id=?1",
                [child.id.to_string()],
            ).unwrap(), 1);
            assert_eq!(f.store.get_agent(child.id).unwrap().assignment_event, 0);
        }
        let blocked = GoalCheckpoint {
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
                tx.create_goal(id, root, GoalSlot::Active, blocked)?;
                Ok(())
            })
            .unwrap();

        let lease = f.run(root, f.branch);
        let running = redirected.then(|| {
            let run = f.run_agent(&child);
            f.operation(
                AgentActor::Session { id: root, lease },
                &send(
                    root,
                    child.id,
                    MailKind::Redirect,
                    None,
                    "Check the new file.",
                ),
            )
            .unwrap();
            run
        });
        let wait = if question {
            let request = send(root, child.id, MailKind::Question, None, "Which file?");
            let mail = accepted(
                f.operation(AgentActor::Session { id: root, lease }, &request)
                    .unwrap(),
            );
            AgentWait::Answer {
                correlation_id: mail.context.id,
                timeout_seconds: Some(3600),
            }
        } else {
            AgentWait::Child {
                agent_id: child.id,
                timeout_seconds: Some(3600),
            }
        };
        let call = tool_call(
            &mut f,
            lease,
            "agent_wait",
            serde_json::to_value(wait).unwrap(),
            EffectKind::ReadOnly,
        );
        assert!(f.store.register_agent_wait(lease, call, &wait, 9).unwrap());
        settle_wait(&mut f, lease, call);
        assert!(f.store.agent_wait(root).unwrap().is_none());
        if let Some(run) = running {
            // Both items are delivered in one batch. The question was sent
            // before the child committed the redirect.
            let through = f.store.mailbox_cursor(child.id).unwrap().accepted;
            assert_eq!(through, 2);
            consume(&mut f, child.id, child.branch_id, run, through);
            run_state(&mut f, run, RunState::Paused);
        }
        if answered || staged {
            let child = f.store.get_agent(child.id).unwrap();
            let (actor, state) = match case {
                Case::CompletedQuestion => (AgentActor::Controller, AgentState::Complete),
                Case::FailedQuestion => (AgentActor::Controller, AgentState::Failed),
                _ => (AgentActor::User, AgentState::Cancelled),
            };
            f.operation(actor, &change(&child, state)).unwrap();
            let answer = f
                .store
                .claim_agent_turn(root, "fixture-qwen", 12)
                .unwrap()
                .unwrap();
            assert!(answer.answer.is_some());
            let branch = f.branch;
            if staged {
                comms::stage(&mut f, root, branch, answer.run.lease());
                assert_eq!(f.store.mailbox_cursor(root).unwrap().read, 0);
            } else {
                let through = f.store.mailbox_cursor(root).unwrap().accepted;
                consume(&mut f, root, branch, answer.run.lease(), through);
            }
            run_state(&mut f, answer.run.lease(), RunState::Completed);
            f.store.settle_agent_turn(answer.run.id, 13).unwrap();
        }
        if legacy {
            // Older daemons wrote the response without retiring the wait.
            let c = rusqlite::Connection::open(&f.path).unwrap();
            assert_eq!(
                c.execute(
                    "UPDATE agent_waits SET retired = 0 WHERE session_id = ?1 AND retired = 1",
                    [root.to_string()]
                )
                .unwrap(),
                1
            );
        }
        if moved {
            let terminal = f.store.get_agent(child.id).unwrap();
            f.store
                .rewrite_cwd_prefix("/state".as_ref(), "/moved".as_ref(), 14)
                .unwrap();
            let after = f.store.get_agent(child.id).unwrap();
            assert!(after.revision > terminal.revision);
            assert_eq!(after.assignment_event, terminal.assignment_event);
        }
        f.reopen();
        let state = f
            .blobs
            .put(b"2".as_slice(), GOAL_STATE_MEDIA_TYPE, 1)
            .unwrap();
        let detail = f
            .blobs
            .put(b"{}".as_slice(), GOAL_EVENT_MEDIA_TYPE, 2)
            .unwrap();
        let now = if case == Case::Expired { 3_600_010 } else { 14 };
        f.store
            .execute_goal_operation(&f.blobs, CommandId::new(), &"clear", now, |tx| {
                tx.checkpoint_goal(
                    id,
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
        assert!(f.store.active_goal(root).unwrap().is_none());
        assert_eq!(
            f.store.agent_wait(root).unwrap(),
            (!answered).then_some(wait)
        );
        if answered || case == Case::Live {
            assert!(
                f.store
                    .claim_agent_turn(root, "fixture-qwen", now + 1)
                    .unwrap()
                    .is_none()
            );
        }
        if answered {
            assert!(!candidates(&f).contains(&root));
            continue;
        }
        if case == Case::Live {
            f.operation(AgentActor::User, &change(&child, AgentState::Cancelled))
                .unwrap();
        } else if case == Case::Expired {
            f.store.send_due_agent_notices(now + 1).unwrap();
            let inbox = f.store.read_agent_inbox(root, 0, 8).unwrap();
            assert_eq!(inbox.len(), 1);
            assert_eq!(
                inbox[0].context.as_ref().unwrap().event,
                Some(MailEvent::WaitTimedOut { wait })
            );
        }
        let wake = f
            .store
            .claim_agent_turn(root, "fixture-qwen", now + 2)
            .unwrap()
            .unwrap();
        assert_eq!(wake.trigger, AgentTurnTrigger::WaitResolved { wait });
    }
}

/// A one-turn answer can read a grandchild's report under a paused root.
/// The waiting agent still needs a full work turn to finish its assignment.
#[test]
fn a_nested_wait_survives_an_answer_turn_under_a_paused_root() {
    nested_wait_under_paused_root(|grandchild| AgentWait::Child {
        agent_id: grandchild,
        timeout_seconds: None,
    });
}

#[test]
fn a_child_timer_survives_an_answer_turn_under_a_paused_root() {
    nested_wait_under_paused_root(|_| AgentWait::Timer { timeout_seconds: 1 });
}

fn nested_wait_under_paused_root(condition: impl FnOnce(AgentId) -> AgentWait) {
    let mut f = Fixture::new();
    let child = f.spawn(f.root);
    let grandchild = f.spawn(child.id);
    let work = f
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 3)
        .unwrap()
        .unwrap();
    let lease = work.run.lease();
    let wait = condition(grandchild.id);
    let call = tool_call(
        &mut f,
        lease,
        "agent_wait",
        serde_json::to_value(wait).unwrap(),
        EffectKind::ReadOnly,
    );
    assert!(f.store.register_agent_wait(lease, call, &wait, 9).unwrap());
    settle_wait(&mut f, lease, call);
    let running = f.store.get_agent(child.id).unwrap();
    f.operation(
        AgentActor::Controller,
        &change(&running, AgentState::Waiting),
    )
    .unwrap();
    f.store.settle_agent_turn(work.run.id, 10).unwrap();

    let root = f.run(f.root, f.branch);
    f.store
        .execute(
            &CommandRequest::new(Command::RequestRunPause { lease: root }),
            11,
        )
        .unwrap();
    run_state(&mut f, root, RunState::Paused);
    f.operation(
        AgentActor::User,
        &change(&grandchild, AgentState::Cancelled),
    )
    .unwrap();
    let answer = f
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 12)
        .unwrap()
        .unwrap();
    assert!(answer.answer.as_ref().is_some_and(|answer| !answer.busy));
    consume(&mut f, child.id, child.branch_id, answer.run.lease(), 1);
    run_state(&mut f, answer.run.lease(), RunState::Completed);
    f.store.settle_agent_turn(answer.run.id, 13).unwrap();
    f.reopen();
    assert_eq!(f.store.mailbox_cursor(child.id).unwrap().read, 1);
    assert_eq!(f.store.agent_wait(child.id).unwrap(), Some(wait));
    assert!(
        f.store
            .claim_agent_turn(child.id, "fixture-qwen", 14)
            .unwrap()
            .is_none()
    );

    let resume_at = if matches!(wait, AgentWait::Timer { .. }) {
        assert_eq!(f.store.send_due_agent_notices(1008).unwrap(), Some(1009));
        assert!(!f.store.agent_wait_is_ready(child.id).unwrap());
        assert_eq!(f.store.send_due_agent_notices(1009).unwrap(), None);
        assert!(f.store.agent_wait_is_ready(child.id).unwrap());
        assert!(
            f.store
                .claim_agent_turn(child.id, "fixture-qwen", 1009)
                .unwrap()
                .is_none()
        );
        assert_eq!(f.store.mailbox_cursor(child.id).unwrap().accepted, 1);
        1010
    } else {
        15
    };
    let paused = f.store.get_run(root.run_id).unwrap();
    f.store
        .execute(
            &CommandRequest::new(Command::ResumeRun {
                run_id: paused.id,
                expected_epoch: paused.epoch,
            }),
            resume_at,
        )
        .unwrap();
    assert!(candidates(&f).contains(&child.id));
    let wake = f
        .store
        .claim_agent_turn(child.id, "fixture-qwen", resume_at + 1)
        .unwrap()
        .unwrap();
    assert!(wake.answer.is_none());
    assert_eq!(wake.trigger, AgentTurnTrigger::WaitResolved { wait });
    assert_eq!(f.store.agent_wait(child.id).unwrap(), None);
}

/// The first completion was answered. The second notice, from the same
/// child and with the same status, still requires a turn after a move.
#[test]
fn moving_a_worktree_cannot_acknowledge_a_new_assignment() {
    let mut f = Fixture::new();
    let root = f.root;
    let branch = f.branch;
    let child = worktree_child(&mut f);
    let lease = f.run_agent(&child);
    run_state(&mut f, lease, RunState::Completed);
    let first = f.store.get_agent(child.id).unwrap();
    f.operation(
        AgentActor::Controller,
        &change(&first, AgentState::Complete),
    )
    .unwrap();

    let parent = f.run(root, branch);
    consume(&mut f, root, branch, parent, 1);
    let redirect = accepted(
        f.operation(
            AgentActor::Session {
                id: root,
                lease: parent,
            },
            &send(
                root,
                child.id,
                MailKind::Redirect,
                None,
                "Check another file.",
            ),
        )
        .unwrap(),
    );
    let wait = AgentWait::Child {
        agent_id: child.id,
        timeout_seconds: None,
    };
    let call = tool_call(
        &mut f,
        parent,
        "agent_wait",
        serde_json::to_value(wait).unwrap(),
        EffectKind::ReadOnly,
    );
    assert!(f.store.register_agent_wait(parent, call, &wait, 9).unwrap());
    settle_wait(&mut f, parent, call);

    let pending = f.store.get_agent(child.id).unwrap();
    let lease = f.run_agent(&pending);
    consume(
        &mut f,
        child.id,
        child.branch_id,
        lease,
        redirect.item.sequence,
    );
    run_state(&mut f, lease, RunState::Completed);
    let second = f.store.get_agent(child.id).unwrap();
    assert!(second.assignment_event > first.assignment_event);
    f.operation(
        AgentActor::Controller,
        &change(&second, AgentState::Complete),
    )
    .unwrap();
    f.store
        .rewrite_cwd_prefix("/state".as_ref(), "/moved".as_ref(), 14)
        .unwrap();
    f.reopen();
    let cursor = f.store.mailbox_cursor(root).unwrap();
    assert_eq!((cursor.read, cursor.accepted), (1, 2));
    assert_eq!(f.store.agent_wait(root).unwrap(), Some(wait));
    assert!(f.store.agent_wait_is_ready(root).unwrap());
}
