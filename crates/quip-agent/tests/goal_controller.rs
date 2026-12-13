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

fn permission(permission: &str) -> BlockReason {
    BlockReason::Permission {
        permission: permission.into(),
        next_action: "Turn it on in /settings.".into(),
    }
}

/// The runtime asks how a settlement would charge the attempt before it
/// settles it, so that a missing permission can block the item instead.
/// Only an attempt counted without progress is charged, and the answer is
/// what settling would leave.
#[test]
fn an_unchanged_charge_predicts_what_settling_would_charge() {
    let mut goal = goal();
    for (attempt, now) in [(1, 0), (2, 1_000), (3, 6_000)] {
        let lease = claim(&mut goal, ROOT, now);
        let progress = goal.work()[&ROOT].progress.clone();
        let charge = goal
            .unchanged_charge(lease, &progress, &AttemptDirective::Continue, now)
            .unwrap()
            .expect("an attempt without progress is charged");
        assert_eq!(charge.consecutive_unchanged(), attempt);
        assert_eq!(charge.exhausted(), attempt == 3);
        // A proposal the controller rejects is charged the same way.
        let mut rejected = completion(1);
        if let AttemptDirective::ProposeCompletion { proposal, .. } = &mut rejected {
            proposal.criteria.clear();
        }
        assert_eq!(
            goal.unchanged_charge(lease, &progress, &rejected, now)
                .unwrap(),
            Some(charge.clone())
        );
        // A wait, a block or a completion is not.
        for directive in [
            AttemptDirective::Wait(WaitReason::ModelQueue),
            AttemptDirective::ObserveBlocked(permission("shell")),
            completion(1),
        ] {
            assert_eq!(
                goal.unchanged_charge(lease, &progress, &directive, now)
                    .unwrap(),
                None,
                "{directive:?}"
            );
        }
        let mut observed = progress.clone();
        observed
            .tool_observations
            .insert(ToolObservation::Fact(Digest([attempt; 32])));
        assert_eq!(
            goal.unchanged_charge(lease, &observed, &AttemptDirective::Continue, now)
                .unwrap(),
            None,
            "progress is never charged"
        );
        let (_, settlement) = settle(&mut goal, lease, AttemptDirective::Continue, now);
        assert_eq!(settlement.retry, charge);
        goal = restart(&goal);
    }
    assert!(matches!(
        goal.unchanged_charge(
            lease(),
            &goal.work()[&ROOT].progress,
            &AttemptDirective::Continue,
            9_000
        ),
        Err(GoalError::StaleLease)
    ));
}

/// A goal blocked on a missing permission is not charged, and `/goal
/// resume` retries it as it is: the item is ready again with a fresh retry
/// state, while an uncertain effect still needs reconciliation.
#[test]
fn resume_retries_work_blocked_on_a_permission_as_it_is() {
    let mut goal = goal();
    no_effect(&mut goal, ROOT, 0);
    let lease = claim(&mut goal, ROOT, 1_000);
    let (status, settlement) = settle(
        &mut goal,
        lease,
        AttemptDirective::ObserveBlocked(permission("shell")),
        1_000,
    );
    assert_eq!(
        status,
        GoalStatus::Blocked {
            block: GoalBlock::Work {
                item: ROOT,
                reason: permission("shell"),
            }
        }
    );
    assert_eq!(settlement.retry.consecutive_unchanged(), 1);
    assert_eq!(goal.next_runnable(99_000), None);
    // A pause keeps it blocked, and resuming retries it.
    apply(
        &mut goal,
        Authority::User,
        GoalCommand::Pause(PauseReason::UserRequested),
        2_000,
    );
    let mut goal = restart(&goal);
    let resumed = apply(
        &mut goal,
        Authority::User,
        GoalCommand::Resume { retry_item: None },
        2_001,
    );
    assert_eq!(
        resumed.event,
        GoalEvent::Resumed {
            retry_item: Some(ROOT)
        }
    );
    assert_eq!(resumed.status, GoalStatus::Running);
    let item = &goal.work()[&ROOT];
    assert_eq!(item.availability, WorkAvailability::Ready);
    assert_eq!(item.retry.consecutive_unchanged(), 0);
    assert_eq!(item.retry.last_reset(), Some(&WorkReset::UserRecovery));
    assert_eq!(goal.next_runnable(2_001), Some(ROOT));

    // Naming the item clears its permission block too.
    let lease = claim(&mut goal, ROOT, 3_000);
    settle(
        &mut goal,
        lease,
        AttemptDirective::ObserveBlocked(permission("shell,file_write")),
        3_000,
    );
    apply(
        &mut goal,
        Authority::User,
        GoalCommand::Resume {
            retry_item: Some(ROOT),
        },
        3_001,
    );
    assert_eq!(goal.next_runnable(3_001), Some(ROOT));

    // Only the user resumes.
    let lease = claim(&mut goal, ROOT, 4_000);
    settle(
        &mut goal,
        lease,
        AttemptDirective::ObserveBlocked(permission("shell")),
        4_000,
    );
    assert!(matches!(
        goal.apply(
            Authority::Agent,
            goal.revision(),
            GoalCommand::Resume { retry_item: None },
            4_001
        ),
        Err(GoalError::Unauthorized)
    ));

    // An uncertain effect elsewhere keeps the goal from resuming.
    controller(
        &mut goal,
        GoalCommand::Register(registration(2, "Run the deploy")),
        4_002,
    );
    let lease = claim(&mut goal, SECOND, 4_002);
    settle(
        &mut goal,
        lease,
        AttemptDirective::ObserveBlocked(BlockReason::UncertainEffect {
            invocation: ToolInvocationId::new(),
        }),
        4_002,
    );
    assert!(matches!(
        goal.apply(
            Authority::User,
            goal.revision(),
            GoalCommand::Resume { retry_item: None },
            4_003
        ),
        Err(GoalError::RecoveryBlocked(
            BlockReason::UncertainEffect { .. }
        ))
    ));
    assert_eq!(
        goal.work()[&ROOT].availability,
        WorkAvailability::Blocked {
            reason: permission("shell")
        }
    );
}

fn transient(error: &str) -> AttemptDirective {
    AttemptDirective::TransientFailure {
        retry_not_before: None,
        pending: None,
        error: error.into(),
    }
}

fn failed(goal: &mut Goal, now: u64, error: &str) -> (GoalStatus, AttemptSettlement) {
    let lease = claim(goal, ROOT, now);
    settle(goal, lease, transient(error), now)
}

/// A model request that failed transiently, after any retries the policy
/// allowed, is an attempt without progress: the goal backs off 1 s, then
/// 5 s, and blocks on the third, and the item keeps the last failure.
#[test]
fn transient_failures_back_off_and_exhaust_like_unchanged_attempts() {
    let mut goal = goal();
    let (status, first) = failed(&mut goal, 10, "Service Unavailable");
    assert_eq!(first.verdict, AttemptVerdict::Continue);
    assert_eq!(first.retry.consecutive_unchanged(), 1);
    assert_eq!(first.retry.last_failure(), Some("Service Unavailable"));
    assert_eq!(
        status,
        GoalStatus::Waiting {
            item: ROOT,
            reason: WaitReason::Backoff { until: 1_010 }
        }
    );
    let mut goal = restart(&goal);
    assert_eq!(
        goal.work()[&ROOT].retry.last_failure(),
        Some("Service Unavailable")
    );
    let (status, second) = failed(&mut goal, 1_010, "Connection refused");
    assert_eq!(second.retry.consecutive_unchanged(), 2);
    assert_eq!(second.retry.last_failure(), Some("Connection refused"));
    assert_eq!(
        status,
        GoalStatus::Waiting {
            item: ROOT,
            reason: WaitReason::Backoff { until: 6_010 }
        }
    );
    let mut goal = restart(&goal);
    let (status, third) = failed(&mut goal, 6_010, "Bad Gateway (after 2 retries)");
    assert!(third.retry.exhausted());
    assert_eq!(
        status,
        GoalStatus::Blocked {
            block: GoalBlock::NoProgress { item: ROOT }
        }
    );
    let goal = restart(&goal);
    assert_eq!(
        goal.work()[&ROOT].retry.last_failure(),
        Some("Bad Gateway (after 2 retries)")
    );
    assert_eq!(goal.next_runnable(99_000), None);
}

/// Progress clears the failure with the rest of the streak, and so does a
/// user's recovery.
#[test]
fn progress_and_recovery_clear_the_last_failure() {
    let mut goal = goal();
    failed(&mut goal, 0, "Service Unavailable");
    let lease = claim(&mut goal, ROOT, 1_000);
    let mut progress = goal.work()[&ROOT].progress.clone();
    progress
        .tool_observations
        .insert(ToolObservation::Effect(Digest([9; 32])));
    let result = controller(
        &mut goal,
        GoalCommand::Settle {
            lease,
            progress,
            directive: transient("Service Unavailable"),
        },
        1_000,
    );
    let GoalEvent::AttemptSettled { settlement } = result.event else {
        panic!("missing settlement");
    };
    assert_eq!(settlement.retry.consecutive_unchanged(), 0);
    assert_eq!(settlement.retry.last_failure(), None);
    assert!(matches!(
        settlement.retry.last_reset(),
        Some(WorkReset::Progress { .. })
    ));
    assert_eq!(result.status, GoalStatus::Running);

    failed(&mut goal, 1_000, "Service Unavailable");
    failed(&mut goal, 2_000, "Service Unavailable");
    failed(&mut goal, 7_000, "Service Unavailable");
    apply(
        &mut goal,
        Authority::User,
        GoalCommand::Resume { retry_item: None },
        8_000,
    );
    let retry = &goal.work()[&ROOT].retry;
    assert_eq!(retry.last_reset(), Some(&WorkReset::UserRecovery));
    assert_eq!(retry.last_failure(), None);
}

/// The last failure always describes the latest unchanged attempt: one
/// that ended without a model failure clears it, and an attempt that was
/// not charged leaves it as it was.
#[test]
fn an_unchanged_attempt_without_a_failure_clears_the_last_failure() {
    let mut goal = goal();
    failed(&mut goal, 0, "Service Unavailable");
    let (_, settled) = no_effect(&mut goal, ROOT, 1_000);
    assert_eq!(settled.retry.consecutive_unchanged(), 2);
    assert_eq!(settled.retry.last_failure(), None);

    failed(&mut goal, 6_000, "Service Unavailable");
    apply(
        &mut goal,
        Authority::User,
        GoalCommand::Resume { retry_item: None },
        7_000,
    );
    let (_, resumed) = failed(&mut goal, 7_000, "Gateway Timeout");
    assert_eq!(resumed.retry.last_failure(), Some("Gateway Timeout"));
    // A wait is not charged and keeps the failure.
    let lease = claim(&mut goal, ROOT, 8_000);
    let (_, waited) = settle(
        &mut goal,
        lease,
        AttemptDirective::Wait(WaitReason::EngineDisabled),
        8_000,
    );
    assert_eq!(waited.retry.consecutive_unchanged(), 1);
    assert_eq!(waited.retry.last_failure(), Some("Gateway Timeout"));
}

/// A mail-started attempt that is not charged yet still records the
/// failure that ended it, and a paused goal's attempt is not charged.
#[test]
fn mail_attempts_record_their_failure_and_halted_attempts_are_not_charged() {
    let mut goal = goal();
    let lease = lease();
    controller(
        &mut goal,
        GoalCommand::Claim {
            item: ROOT,
            lease,
            mail: true,
        },
        0,
    );
    let (_, mail) = settle(&mut goal, lease, transient("Service Unavailable"), 0);
    assert_eq!(mail.retry.consecutive_unchanged(), 0);
    assert_eq!(mail.retry.mail_unchanged(), 1);
    assert_eq!(mail.retry.last_failure(), Some("Service Unavailable"));

    let lease = claim(&mut goal, ROOT, 10);
    apply(
        &mut goal,
        Authority::User,
        GoalCommand::Pause(PauseReason::UserRequested),
        11,
    );
    let (status, halted) = settle(&mut goal, lease, transient("Retry cancelled"), 12);
    assert_eq!(halted.verdict, AttemptVerdict::Halted);
    assert_eq!(halted.retry.consecutive_unchanged(), 0);
    assert_eq!(halted.retry.last_failure(), Some("Service Unavailable"));
    assert_eq!(
        status,
        GoalStatus::Paused {
            reason: PauseReason::UserRequested
        }
    );
}

/// The charge the runtime asks for before settling carries the failure
/// that settling would keep, cut to the retry record's limit.
#[test]
fn an_unchanged_charge_keeps_a_bounded_failure() {
    let mut goal = goal();
    let lease = claim(&mut goal, ROOT, 0);
    let progress = goal.work()[&ROOT].progress.clone();
    let long = "é".repeat(quip_types::MAX_RETRY_ERROR_BYTES);
    let charge = goal
        .unchanged_charge(lease, &progress, &transient(&long), 0)
        .unwrap()
        .expect("a transient failure without progress is charged");
    let kept = charge.last_failure().unwrap();
    assert_eq!(kept.len(), quip_types::MAX_RETRY_ERROR_BYTES);
    assert!(long.starts_with(kept));
    let (_, settlement) = settle(&mut goal, lease, transient(&long), 0);
    assert_eq!(settlement.retry, charge);
}

/// The failure is an optional field: a record from an older Quip reads
/// without it, and a record without one does not write it.
#[test]
fn the_last_failure_is_optional_in_stored_records() {
    let older: WorkRetry = serde_json::from_value(serde_json::json!({
        "consecutive_unchanged": 1,
        "eligible_at": 1_000,
        "last_reset": null,
    }))
    .unwrap();
    assert_eq!(older.consecutive_unchanged(), 1);
    assert_eq!(older.last_failure(), None);
    let written = serde_json::to_value(&older).unwrap();
    assert!(written.get("last_failure").is_none(), "{written}");

    let mut goal = goal();
    failed(&mut goal, 0, "Service Unavailable");
    let retry = goal.work()[&ROOT].retry.clone();
    let written = serde_json::to_value(&retry).unwrap();
    assert_eq!(written["last_failure"], "Service Unavailable");
    assert_eq!(serde_json::from_value::<WorkRetry>(written).unwrap(), retry);
}

fn limited(until: u64) -> AttemptDirective {
    AttemptDirective::TransientFailure {
        error: "Slow down".into(),
        retry_not_before: Some(until),
        pending: None,
    }
}

#[test]
fn retry_after_survives_a_pause_before_settlement_and_restart() {
    let mut goal = goal();
    let lease = claim(&mut goal, ROOT, 10);
    apply(
        &mut goal,
        Authority::User,
        GoalCommand::Pause(PauseReason::UserRequested),
        11,
    );
    let (_, halted) = settle(&mut goal, lease, limited(60_000), 12);
    assert_eq!(halted.verdict, AttemptVerdict::Halted);
    assert_eq!(halted.retry.consecutive_unchanged(), 0);
    assert_eq!(halted.retry.last_failure(), None);
    let mut goal = restart(&goal);
    apply(
        &mut goal,
        Authority::User,
        GoalCommand::Resume { retry_item: None },
        13,
    );
    assert_eq!(goal.next_runnable(13), None);
    assert_eq!(goal.next_runnable(59_999), None);
    assert_eq!(goal.next_runnable(60_000), Some(ROOT));
}

#[test]
fn retry_after_extends_but_never_shortens_goal_backoff_or_grants_an_extra_attempt() {
    let mut goal = goal();
    for (start, deadline, until) in [(10, 15_010, 15_010), (15_010, 15_100, 20_010)] {
        let lease = claim(&mut goal, ROOT, start);
        let predicted = goal
            .unchanged_charge(
                lease,
                &goal.work()[&ROOT].progress,
                &limited(deadline),
                start,
            )
            .unwrap()
            .unwrap();
        let (status, step) = settle(&mut goal, lease, limited(deadline), start);
        assert_eq!(step.retry, predicted);
        assert_eq!(step.retry.eligible_at(), Some(until));
        assert_eq!(
            status,
            GoalStatus::Waiting {
                item: ROOT,
                reason: WaitReason::Backoff { until }
            }
        );
        goal = restart(&goal);
        assert_eq!(goal.next_runnable(until - 1), None);
        assert_eq!(goal.next_runnable(until), Some(ROOT));
    }
    let lease = claim(&mut goal, ROOT, 20_010);
    let (status, last) = settle(&mut goal, lease, limited(99_000), 20_010);
    assert_eq!(last.retry.eligible_at(), None);
    assert_eq!(
        status,
        GoalStatus::Blocked {
            block: GoalBlock::NoProgress { item: ROOT }
        }
    );
    assert_eq!(goal.next_runnable(100_000), None);
}

#[test]
fn retry_after_survives_progress_and_a_pending_child_without_charging_a_failure() {
    for pending in [false, true] {
        let mut goal = goal();
        let lease = claim(&mut goal, ROOT, 10);
        let mut progress = goal.work()[&ROOT].progress.clone();
        if !pending {
            progress
                .tool_observations
                .insert(ToolObservation::Effect(Digest([11; 32])));
        }
        let directive = AttemptDirective::TransientFailure {
            error: "Slow down".into(),
            retry_not_before: Some(6_000),
            pending: pending.then(|| WaitReason::Child {
                session: SessionId::new(),
            }),
        };
        controller(
            &mut goal,
            GoalCommand::Settle {
                lease,
                progress: progress.clone(),
                directive,
            },
            10,
        );
        let mut goal = restart(&goal);
        if pending {
            progress
                .tool_observations
                .insert(ToolObservation::Effect(Digest([13; 32])));
            controller(
                &mut goal,
                GoalCommand::Observe {
                    item: ROOT,
                    progress,
                    availability: WorkAvailability::Ready,
                },
                15,
            );
        }
        let retry = &goal.work()[&ROOT].retry;
        assert_eq!(retry.consecutive_unchanged(), 0);
        assert_eq!(retry.last_failure(), None);
        assert_eq!(goal.next_runnable(5_999), None);
        assert_eq!(goal.next_runnable(6_000), Some(ROOT));
    }
}
