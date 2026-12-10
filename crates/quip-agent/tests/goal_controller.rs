use quip_agent::goals::*;
use quip_types::{CommandId, GoalId, RunId, RunLease, SessionId, ToolInvocationId};
use std::collections::{BTreeMap, BTreeSet};

const ROOT: WorkItemId = WorkItemId(1);
const SECOND: WorkItemId = WorkItemId(2);
const CRITERION: CriterionId = CriterionId(1);

fn criteria(revision: u64) -> GoalCriteria {
    GoalCriteria {
        revision,
        criteria: BTreeMap::from([(
            CRITERION,
            Criterion {
                description: "Acknowledge the received decision".into(),
                artifacts: BTreeSet::new(),
                required_checks: BTreeMap::new(),
            },
        )]),
    }
}

fn registration(key: u8, label: &str) -> WorkRegistration {
    WorkRegistration {
        key: Digest([key; 32]),
        label: label.into(),
        progress: ProgressSnapshot {
            criteria_revision: 1,
            ..ProgressSnapshot::default()
        },
        availability: WorkAvailability::Ready,
    }
}

fn goal() -> Goal {
    Goal::new(
        GoalId::new(),
        GoalOwner::Root {
            session: SessionId::new(),
        },
        "Act on the decision".into(),
        criteria(1),
        registration(1, "Read the decision"),
    )
    .unwrap()
}

fn restart(goal: &Goal) -> Goal {
    serde_json::from_slice(&serde_json::to_vec(goal).unwrap()).unwrap()
}

fn apply(goal: &mut Goal, authority: Authority, command: GoalCommand, now: u64) -> GoalTransition {
    let revision = goal.revision();
    goal.apply(authority, revision, command, now).unwrap()
}

fn controller(goal: &mut Goal, command: GoalCommand, now: u64) -> GoalTransition {
    apply(goal, Authority::Controller, command, now)
}

fn lease() -> RunLease {
    RunLease {
        run_id: RunId::new(),
        epoch: 1,
    }
}

fn claim(goal: &mut Goal, item: WorkItemId, now: u64) -> RunLease {
    let lease = lease();
    controller(
        goal,
        GoalCommand::Claim {
            item,
            lease,
            mail: false,
        },
        now,
    );
    lease
}

fn settle(
    goal: &mut Goal,
    lease: RunLease,
    directive: AttemptDirective,
    now: u64,
) -> (GoalStatus, AttemptSettlement) {
    let item = goal.attempt().unwrap().item;
    let progress = goal.work()[&item].progress.clone();
    let result = controller(
        goal,
        GoalCommand::Settle {
            lease,
            progress,
            directive,
        },
        now,
    );
    let GoalEvent::AttemptSettled { settlement } = result.event else {
        panic!("missing settlement");
    };
    (result.status, *settlement)
}

fn mail_attempt(goal: &mut Goal, item: WorkItemId, now: u64) -> (GoalStatus, AttemptSettlement) {
    let lease = lease();
    controller(
        goal,
        GoalCommand::Claim {
            item,
            lease,
            mail: true,
        },
        now,
    );
    settle(goal, lease, AttemptDirective::Continue, now)
}

fn no_effect(goal: &mut Goal, item: WorkItemId, now: u64) -> (GoalStatus, AttemptSettlement) {
    let lease = claim(goal, item, now);
    settle(goal, lease, AttemptDirective::Continue, now)
}

/// Mail-started attempts without progress are not charged until the fourth
/// in a row; an attempt that mail did not start ends the run of them.
#[test]
fn mail_attempts_are_not_charged_until_the_fourth() {
    let mut goal = goal();
    for now in [10, 20, 30] {
        let (status, settled) = mail_attempt(&mut goal, ROOT, now);
        assert!(settled.start.mail);
        assert_eq!(settled.retry.consecutive_unchanged(), 0);
        assert_eq!(status, GoalStatus::Running);
        goal = restart(&goal);
        assert_eq!(goal.next_runnable(now), Some(ROOT));
    }
    assert_eq!(goal.work()[&ROOT].retry.mail_unchanged(), 3);
    let (status, fourth) = mail_attempt(&mut goal, ROOT, 40);
    assert_eq!(fourth.retry.consecutive_unchanged(), 1);
    assert_eq!(
        status,
        GoalStatus::Waiting {
            item: ROOT,
            reason: WaitReason::Backoff { until: 1_040 }
        }
    );
    // A work attempt is charged and starts the count of mail attempts again.
    let (_, work) = no_effect(&mut goal, ROOT, 1_040);
    assert_eq!(work.retry.consecutive_unchanged(), 2);
    assert_eq!(work.retry.mail_unchanged(), 0);
    let (_, mail) = mail_attempt(&mut goal, ROOT, 6_040);
    assert_eq!(mail.retry.consecutive_unchanged(), 2);
    assert_eq!(mail.retry.mail_unchanged(), 1);
}

#[test]
fn no_effect_continuations_back_off_and_exhaust_across_restarts() {
    let mut goal = goal();
    // A successful model response alone simply settles a continuation. Its
    // text and token usage are not inputs to the retry decision.
    let (status, first) = no_effect(&mut goal, ROOT, 10);
    assert_eq!(first.fingerprint, first.start.fingerprint);
    assert_eq!(first.retry.consecutive_unchanged(), 1);
    assert_eq!(
        status,
        GoalStatus::Waiting {
            item: ROOT,
            reason: WaitReason::Backoff { until: 1_010 }
        }
    );
    let mut goal = restart(&goal);
    assert_eq!(goal.next_runnable(1_009), None);
    assert_eq!(goal.next_runnable(1_010), Some(ROOT));
    let (status, second) = no_effect(&mut goal, ROOT, 1_010);
    assert_ne!(first.start.lease, second.start.lease);
    assert_eq!(first.fingerprint, second.fingerprint);
    assert_eq!(second.retry.consecutive_unchanged(), 2);
    assert_eq!(
        status,
        GoalStatus::Waiting {
            item: ROOT,
            reason: WaitReason::Backoff { until: 6_010 }
        }
    );
    let mut goal = restart(&goal);
    let (status, third) = no_effect(&mut goal, ROOT, 6_010);
    assert_eq!(third.retry.consecutive_unchanged(), 3);
    assert!(third.retry.exhausted());
    assert_eq!(
        status,
        GoalStatus::Blocked {
            block: GoalBlock::NoProgress { item: ROOT }
        }
    );
    let mut goal = restart(&goal);
    controller(
        &mut goal,
        GoalCommand::Rename {
            item: ROOT,
            label: "Rephrased work".into(),
        },
        6_011,
    );
    assert!(matches!(
        goal.apply(
            Authority::Controller,
            goal.revision(),
            GoalCommand::Register(registration(1, "Try a fourth time")),
            6_011
        ),
        Err(GoalError::AlreadyRegistered(ROOT))
    ));
    controller(
        &mut goal,
        GoalCommand::TrackArtifacts {
            item: ROOT,
            artifacts: BTreeMap::from([(ArtifactId(1), None)]),
        },
        6_011,
    );
    assert_eq!(goal.next_runnable(99_000), None);
    assert!(matches!(
        goal.apply(
            Authority::Controller,
            goal.revision(),
            GoalCommand::Claim {
                item: ROOT,
                lease: lease(),
                mail: false,
            },
            99_000
        ),
        Err(GoalError::NotRunnable)
    ));
    let resumed = apply(
        &mut goal,
        Authority::User,
        GoalCommand::Resume { retry_item: None },
        99_000,
    );
    assert_eq!(
        resumed.event,
        GoalEvent::Resumed {
            retry_item: Some(ROOT)
        }
    );
    assert_eq!(
        goal.work()[&ROOT].retry.last_reset(),
        Some(&WorkReset::UserRecovery)
    );
    assert_eq!(goal.next_runnable(99_000), Some(ROOT));
}

#[test]
fn a_new_settled_fact_resets_exhaustion_but_duplicate_facts_do_not() {
    let mut goal = goal();
    no_effect(&mut goal, ROOT, 0);
    no_effect(&mut goal, ROOT, 1_000);
    no_effect(&mut goal, ROOT, 6_000);
    let mut progress = goal.work()[&ROOT].progress.clone();
    let fact = ToolObservation::Fact(Digest([5; 32]));
    progress.tool_observations.insert(fact);
    controller(
        &mut goal,
        GoalCommand::Observe {
            item: ROOT,
            progress: progress.clone(),
            availability: WorkAvailability::Ready,
        },
        6_001,
    );
    let retry = &goal.work()[&ROOT].retry;
    assert_eq!(retry.consecutive_unchanged(), 0);
    let Some(WorkReset::Progress { delta }) = retry.last_reset() else {
        panic!("missing reset reason");
    };
    assert_eq!(delta.tool_observations, BTreeSet::from([fact]));
    no_effect(&mut goal, ROOT, 6_001);
    controller(
        &mut goal,
        GoalCommand::Observe {
            item: ROOT,
            progress,
            availability: WorkAvailability::Ready,
        },
        6_002,
    );
    assert_eq!(goal.work()[&ROOT].retry.consecutive_unchanged(), 1);
    assert_eq!(goal.next_runnable(6_002), None);
}

#[test]
fn a_live_child_wait_does_not_charge_an_attempt_and_a_consumed_result_wakes_it() {
    let mut goal = goal();
    no_effect(&mut goal, ROOT, 0);
    let lease = claim(&mut goal, ROOT, 1_000);
    let reason = WaitReason::Child {
        session: SessionId::new(),
    };
    let (status, settlement) = settle(
        &mut goal,
        lease,
        AttemptDirective::Wait(reason.clone()),
        1_001,
    );
    assert_eq!(status, GoalStatus::Waiting { item: ROOT, reason });
    assert_eq!(settlement.retry.consecutive_unchanged(), 1);
    let mut goal = restart(&goal);
    assert_eq!(goal.next_runnable(50_000), None);
    let mut progress = goal.work()[&ROOT].progress.clone();
    progress
        .dependency_changes
        .insert(ConsumedDependencyChange {
            dependency: DependencyId(1),
            from: DependencyState::Waiting,
            to: DependencyState::Complete,
        });
    controller(
        &mut goal,
        GoalCommand::Observe {
            item: ROOT,
            progress,
            availability: WorkAvailability::Ready,
        },
        50_001,
    );
    assert_eq!(goal.next_runnable(50_001), Some(ROOT));
    assert_eq!(goal.work()[&ROOT].retry.consecutive_unchanged(), 0);
}

#[test]
fn exhausting_one_item_switches_to_independent_work() {
    let mut goal = goal();
    no_effect(&mut goal, ROOT, 0);
    no_effect(&mut goal, ROOT, 1_000);
    controller(
        &mut goal,
        GoalCommand::Register(registration(2, "Check another source")),
        6_000,
    );
    let (status, third) = no_effect(&mut goal, ROOT, 6_000);
    assert!(third.retry.exhausted());
    assert_eq!(status, GoalStatus::Running);
    let mut goal = restart(&goal);
    assert_eq!(goal.next_runnable(6_000), Some(SECOND));
    let (status, _) = no_effect(&mut goal, SECOND, 6_000);
    assert_eq!(
        status,
        GoalStatus::Waiting {
            item: SECOND,
            reason: WaitReason::Backoff { until: 7_000 }
        }
    );
}

#[test]
fn actionable_updates_and_independent_work_defeat_blocked_proposals() {
    let mut goal = goal();
    let reason = BlockReason::Permission {
        permission: "write".into(),
        next_action: "Ask the user for access".into(),
    };
    let proposed = |actionable_updates| AttemptDirective::ProposeBlocked {
        reason: reason.clone(),
        assessment: BlockAssessment {
            confirmed_blocker: Some(reason.clone()),
            actionable_updates,
        },
    };
    let lease = claim(&mut goal, ROOT, 0);
    let (_, first) = settle(&mut goal, lease, proposed(true), 0);
    assert_eq!(
        first.verdict,
        AttemptVerdict::BlockProposalRejected {
            reason: BlockRejection::ActionableUpdate
        }
    );
    controller(
        &mut goal,
        GoalCommand::Register(registration(2, "Use another source")),
        1_000,
    );
    let lease = claim(&mut goal, ROOT, 1_000);
    let (state, second) = settle(&mut goal, lease, proposed(false), 1_000);
    assert_eq!(state, GoalStatus::Running);
    assert_eq!(
        second.verdict,
        AttemptVerdict::BlockProposalRejected {
            reason: BlockRejection::IndependentWork
        }
    );
    assert_eq!(second.retry.consecutive_unchanged(), 2);
    let progress = goal.work()[&SECOND].progress.clone();
    controller(
        &mut goal,
        GoalCommand::Observe {
            item: SECOND,
            progress,
            availability: WorkAvailability::Finished,
        },
        6_000,
    );
    let lease = claim(&mut goal, ROOT, 6_000);
    let (state, third) = settle(&mut goal, lease, proposed(false), 6_000);
    assert_eq!(
        state,
        GoalStatus::Blocked {
            block: GoalBlock::Work {
                item: ROOT,
                reason: reason.clone()
            }
        }
    );
    assert_eq!(third.verdict, AttemptVerdict::Blocked { reason });
    assert_eq!(third.retry.consecutive_unchanged(), 2);
}

#[test]
fn pause_and_cancel_survive_restart_and_no_follow_up_bypasses_uncertain_effects() {
    let mut goal = goal();
    controller(
        &mut goal,
        GoalCommand::Register(registration(2, "Independent read")),
        0,
    );
    let lease = claim(&mut goal, ROOT, 0);
    controller(&mut goal, GoalCommand::Pause(PauseReason::TurnAborted), 1);
    let mut goal = restart(&goal);
    assert_eq!(
        goal.status(2),
        GoalStatus::Paused {
            reason: PauseReason::TurnAborted
        }
    );
    assert_eq!(goal.next_runnable(2), None);
    assert!(matches!(
        goal.apply(
            Authority::User,
            goal.revision(),
            GoalCommand::Resume { retry_item: None },
            2
        ),
        Err(GoalError::ActiveAttempt)
    ));
    let invocation = ToolInvocationId::new();
    let uncertain = BlockReason::UncertainEffect { invocation };
    let (_, halted) = settle(
        &mut goal,
        lease,
        AttemptDirective::ObserveBlocked(uncertain.clone()),
        3,
    );
    assert_eq!(halted.verdict, AttemptVerdict::Halted);
    assert_eq!(halted.retry.consecutive_unchanged(), 0);
    assert!(matches!(
        goal.apply(
            Authority::User,
            goal.revision(),
            GoalCommand::Resume {
                retry_item: Some(SECOND)
            },
            4
        ),
        Err(GoalError::RecoveryBlocked(_))
    ));
    let progress = goal.work()[&ROOT].progress.clone();
    assert!(matches!(
        goal.apply(
            Authority::Controller,
            goal.revision(),
            GoalCommand::Observe {
                item: ROOT,
                progress,
                availability: WorkAvailability::Ready,
            },
            4
        ),
        Err(GoalError::RecoveryBlocked(_))
    ));
    apply(&mut goal, Authority::User, GoalCommand::Cancel, 4);
    let mut goal = restart(&goal);
    assert!(matches!(
        goal.apply(Authority::User, goal.revision(), GoalCommand::Reopen, 5),
        Err(GoalError::RecoveryBlocked(_))
    ));
    let receipt = CommandId::new();
    assert!(
        goal.apply(
            Authority::Controller,
            goal.revision(),
            GoalCommand::ReconcileEffect {
                item: ROOT,
                invocation: ToolInvocationId::new(),
                receipt,
                availability: WorkAvailability::Ready,
            },
            5
        )
        .is_err()
    );
    controller(
        &mut goal,
        GoalCommand::ReconcileEffect {
            item: ROOT,
            invocation,
            receipt,
            availability: WorkAvailability::Ready,
        },
        6,
    );
    assert_eq!(goal.status(6), GoalStatus::Cancelled);
    assert_eq!(goal.next_runnable(6), None);
    apply(&mut goal, Authority::User, GoalCommand::Reopen, 7);
    assert_eq!(goal.next_runnable(7), Some(ROOT));
}

fn completion(revision: u64) -> AttemptDirective {
    let evidence = EvidenceId(1);
    let proposal = CompletionProposal {
        criteria_revision: revision,
        criteria: BTreeMap::from([(
            CRITERION,
            CriterionCompletion {
                evidence: BTreeSet::from([evidence]),
                checks: BTreeMap::new(),
            },
        )]),
        limitations: Vec::new(),
    };
    let context = CompletionContext {
        evidence: BTreeMap::from([(
            evidence,
            CriterionEvidence {
                criteria_revision: revision,
                criterion: CRITERION,
                met: true,
                basis: EvidenceBasis::AgentAssessment {
                    statement: "The decision has a durable acknowledgement.".into(),
                },
            },
        )]),
        ..CompletionContext::default()
    };
    AttemptDirective::ProposeCompletion { proposal, context }
}

#[test]
fn rejected_completion_proposals_without_progress_exhaust_like_other_attempts() {
    let mut goal = goal();
    for (attempt, now) in [(1, 0), (2, 1_000), (3, 6_000)] {
        let running = claim(&mut goal, ROOT, now);
        let AttemptDirective::ProposeCompletion {
            mut proposal,
            context,
        } = completion(1)
        else {
            unreachable!();
        };
        proposal.criteria.clear();
        proposal.limitations.push(format!("Model report {attempt}"));
        let (status, settlement) = settle(
            &mut goal,
            running,
            AttemptDirective::ProposeCompletion { proposal, context },
            now,
        );
        assert!(matches!(
            settlement.verdict,
            AttemptVerdict::CompletionRejected { .. }
        ));
        assert_eq!(settlement.retry.consecutive_unchanged(), attempt);
        assert_eq!(settlement.start.fingerprint, settlement.fingerprint);
        if attempt == 3 {
            assert_eq!(
                status,
                GoalStatus::Blocked {
                    block: GoalBlock::NoProgress { item: ROOT }
                }
            );
        }
        goal = restart(&goal);
    }
}

#[test]
fn confirmed_unknown_effect_blocks_even_when_other_items_can_run() {
    let mut goal = goal();
    controller(
        &mut goal,
        GoalCommand::Register(registration(2, "Independent read")),
        0,
    );
    let running = claim(&mut goal, ROOT, 0);
    let reason = BlockReason::UncertainEffect {
        invocation: ToolInvocationId::new(),
    };
    let (status, _) = settle(
        &mut goal,
        running,
        AttemptDirective::ProposeBlocked {
            reason: reason.clone(),
            assessment: BlockAssessment {
                confirmed_blocker: Some(reason.clone()),
                actionable_updates: true,
            },
        },
        1,
    );
    assert_eq!(
        status,
        GoalStatus::Blocked {
            block: GoalBlock::Work { item: ROOT, reason }
        }
    );
    assert_eq!(goal.next_runnable(1), None);
}

#[test]
fn only_user_edits_root_criteria_and_stale_attempts_cannot_complete_new_revisions() {
    let mut goal = goal();
    let lease = claim(&mut goal, ROOT, 0);
    let old = goal.revision();
    let edit = || GoalCommand::Edit {
        objective: "Acknowledge the decision concisely".into(),
        criteria: criteria(2),
    };
    assert!(matches!(
        goal.apply(Authority::Agent, old, edit(), 1),
        Err(GoalError::Unauthorized)
    ));
    assert!(matches!(
        goal.apply(Authority::Parent(SessionId::new()), old, edit(), 1),
        Err(GoalError::Unauthorized)
    ));
    assert_eq!(goal.revision(), old);
    apply(&mut goal, Authority::User, edit(), 2);
    assert_eq!(goal.criteria().revision, 2);
    let progress = goal.work()[&ROOT].progress.clone();
    assert!(matches!(
        goal.apply(
            Authority::Controller,
            goal.revision(),
            GoalCommand::Settle {
                lease: RunLease { epoch: 2, ..lease },
                progress,
                directive: completion(2)
            },
            3
        ),
        Err(GoalError::StaleLease)
    ));
    let (status, stale) = settle(&mut goal, lease, completion(2), 3);
    assert_eq!(status, GoalStatus::Running);
    assert!(matches!(
        stale.verdict,
        AttemptVerdict::CompletionRejected { .. }
    ));
    assert_eq!(stale.retry.consecutive_unchanged(), 0);
    let next = claim(&mut goal, ROOT, 4);
    let (status, accepted) = settle(&mut goal, next, completion(2), 5);
    assert_eq!(status, GoalStatus::Complete);
    assert!(matches!(accepted.verdict, AttemptVerdict::Complete { .. }));
    assert_eq!(restart(&goal).completion().unwrap().criteria_revision(), 2);
}
