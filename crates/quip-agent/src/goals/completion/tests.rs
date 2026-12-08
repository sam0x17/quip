use super::*;

const CODE: CriterionId = CriterionId(1);
const REVIEW: CriterionId = CriterionId(2);
const PROJECT: ArtifactId = ArtifactId(1);
const LOG: ArtifactId = ArtifactId(2);
const TEST_SUITE: CheckId = CheckId(1);
const TEST_RESULT: EvidenceId = EvidenceId(1);
const CODE_EVIDENCE: EvidenceId = EvidenceId(2);
const REVIEW_EVIDENCE: EvidenceId = EvidenceId(3);

fn version(revision: Revision, digest: u8) -> ArtifactVersion {
    ArtifactVersion {
        revision,
        digest: Digest([digest; 32]),
    }
}

fn fixture() -> (GoalCriteria, CompletionProposal, CompletionContext) {
    let criteria = GoalCriteria {
        revision: 7,
        criteria: BTreeMap::from([
            (
                CODE,
                Criterion {
                    description: "The project passes its regression suite.".into(),
                    artifacts: BTreeSet::from([PROJECT]),
                    required_checks: BTreeMap::from([(TEST_SUITE, BTreeSet::from([PROJECT]))]),
                },
            ),
            (
                REVIEW,
                Criterion {
                    description: "Review notes answer the owner's question.".into(),
                    artifacts: BTreeSet::new(),
                    required_checks: BTreeMap::new(),
                },
            ),
        ]),
    };
    let proposal = CompletionProposal {
        criteria_revision: 7,
        criteria: BTreeMap::from([
            (
                CODE,
                CriterionCompletion {
                    evidence: BTreeSet::from([CODE_EVIDENCE]),
                    checks: BTreeMap::from([(TEST_SUITE, TEST_RESULT)]),
                },
            ),
            (
                REVIEW,
                CriterionCompletion {
                    evidence: BTreeSet::from([REVIEW_EVIDENCE]),
                    checks: BTreeMap::new(),
                },
            ),
        ]),
        limitations: vec!["The regression suite uses local fixtures.".into()],
    };
    let context = CompletionContext {
        artifacts: BTreeMap::from([(PROJECT, version(4, 11)), (LOG, version(1, 44))]),
        evidence: BTreeMap::from([
            (
                CODE_EVIDENCE,
                CriterionEvidence {
                    criteria_revision: 7,
                    criterion: CODE,
                    met: true,
                    basis: EvidenceBasis::Verification {
                        check: TEST_SUITE,
                        outcome: TEST_RESULT,
                    },
                },
            ),
            (
                REVIEW_EVIDENCE,
                CriterionEvidence {
                    criteria_revision: 7,
                    criterion: REVIEW,
                    met: true,
                    basis: EvidenceBasis::AgentAssessment {
                        statement: "The review notes answer both parts of the question.".into(),
                    },
                },
            ),
        ]),
        checks: BTreeMap::from([(
            TEST_SUITE,
            VerificationOutcome {
                check: TEST_SUITE,
                record: TEST_RESULT,
                criteria_revision: 7,
                passed: true,
                artifacts: BTreeMap::from([(PROJECT, version(4, 11))]),
            },
        )]),
        ..CompletionContext::default()
    };
    (criteria, proposal, context)
}

#[test]
fn completion_records_exact_evidence_checks_revision_and_limitations() {
    let (criteria, proposal, context) = fixture();
    let record = validate_completion(&criteria, &proposal, &context).unwrap();
    assert_eq!(record.criteria_revision(), 7);
    assert_eq!(record.criteria(), &proposal.criteria);
    assert_eq!(record.limitations(), &proposal.limitations);
    let restored: CompletionRecord =
        serde_json::from_slice(&serde_json::to_vec(&record).unwrap()).unwrap();
    assert_eq!(restored, record);
}

#[test]
fn a_closing_statement_cannot_replace_missing_criterion_evidence() {
    let (criteria, mut proposal, context) = fixture();
    proposal.criteria.remove(&REVIEW);
    proposal.limitations.push("Everything is complete.".into());
    assert_eq!(
        validate_completion(&criteria, &proposal, &context),
        Err(CompletionError::MissingCriterion(REVIEW)),
    );
}

#[test]
fn criteria_revision_changes_fence_old_proposals_and_evidence() {
    let (mut criteria, mut proposal, mut context) = fixture();
    criteria.revision = 8;
    assert_eq!(
        validate_completion(&criteria, &proposal, &context),
        Err(CompletionError::StaleCriteria {
            proposed: 7,
            current: 8,
        }),
    );
    proposal.criteria_revision = 8;
    context
        .checks
        .get_mut(&TEST_SUITE)
        .unwrap()
        .criteria_revision = 8;
    assert_eq!(
        validate_completion(&criteria, &proposal, &context),
        Err(CompletionError::StaleEvidence(CODE_EVIDENCE)),
    );
}

#[test]
fn evidence_must_be_accepted_for_its_criterion_and_find_it_met() {
    let (criteria, proposal, mut context) = fixture();
    let mut observation = context.evidence.remove(&REVIEW_EVIDENCE).unwrap();
    assert_eq!(
        validate_completion(&criteria, &proposal, &context),
        Err(CompletionError::MissingEvidence(REVIEW_EVIDENCE)),
    );
    observation.criterion = CODE;
    context.evidence.insert(REVIEW_EVIDENCE, observation);
    assert_eq!(
        validate_completion(&criteria, &proposal, &context),
        Err(CompletionError::StaleEvidence(REVIEW_EVIDENCE)),
    );
    let observation = context.evidence.get_mut(&REVIEW_EVIDENCE).unwrap();
    observation.criterion = REVIEW;
    observation.met = false;
    assert_eq!(
        validate_completion(&criteria, &proposal, &context),
        Err(CompletionError::EvidenceNotMet(REVIEW_EVIDENCE)),
    );
}

#[test]
fn the_current_check_must_exist_and_pass() {
    let (criteria, proposal, mut context) = fixture();
    let mut outcome = context.checks.remove(&TEST_SUITE).unwrap();
    assert_eq!(
        validate_completion(&criteria, &proposal, &context),
        Err(CompletionError::MissingCheck(TEST_SUITE)),
    );
    outcome.passed = false;
    context.checks.insert(TEST_SUITE, outcome);
    assert_eq!(
        validate_completion(&criteria, &proposal, &context),
        Err(CompletionError::FailedCheck(TEST_SUITE)),
    );
}

#[test]
fn an_older_pass_cannot_supersede_a_later_failure() {
    let (criteria, mut proposal, mut context) = fixture();
    let outcome = context.checks.get_mut(&TEST_SUITE).unwrap();
    outcome.record = EvidenceId(4);
    outcome.passed = false;
    assert_eq!(
        validate_completion(&criteria, &proposal, &context),
        Err(CompletionError::StaleCheck(TEST_SUITE)),
    );
    proposal
        .criteria
        .get_mut(&CODE)
        .unwrap()
        .checks
        .insert(TEST_SUITE, EvidenceId(4));
    assert_eq!(
        validate_completion(&criteria, &proposal, &context),
        Err(CompletionError::FailedCheck(TEST_SUITE)),
    );
}

#[test]
fn verification_is_bound_to_check_identity_and_artifact_scope() {
    let (criteria, proposal, mut context) = fixture();
    context.checks.get_mut(&TEST_SUITE).unwrap().check = CheckId(2);
    assert_eq!(
        validate_completion(&criteria, &proposal, &context),
        Err(CompletionError::StaleCheck(TEST_SUITE)),
    );
    let outcome = context.checks.get_mut(&TEST_SUITE).unwrap();
    outcome.check = TEST_SUITE;
    outcome.artifacts = BTreeMap::from([(LOG, version(1, 44))]);
    assert_eq!(
        validate_completion(&criteria, &proposal, &context),
        Err(CompletionError::InvalidCheckScope(TEST_SUITE)),
    );
}

#[test]
fn current_artifact_revision_and_digest_are_both_required() {
    let (criteria, proposal, mut context) = fixture();
    for replacement in [version(5, 11), version(4, 12)] {
        context.artifacts.insert(PROJECT, replacement);
        assert_eq!(
            validate_completion(&criteria, &proposal, &context),
            Err(CompletionError::StaleArtifact(PROJECT)),
        );
    }
}

#[test]
fn current_inspected_artifact_can_support_a_non_code_criterion() {
    let (mut criteria, proposal, mut context) = fixture();
    criteria
        .criteria
        .get_mut(&REVIEW)
        .unwrap()
        .artifacts
        .insert(LOG);
    let observation = context.evidence.get_mut(&REVIEW_EVIDENCE).unwrap();
    observation.basis = EvidenceBasis::ArtifactInspection {
        artifacts: BTreeMap::from([(LOG, version(1, 44))]),
    };
    validate_completion(&criteria, &proposal, &context).unwrap();
    context.artifacts.insert(LOG, version(2, 45));
    assert_eq!(
        validate_completion(&criteria, &proposal, &context),
        Err(CompletionError::StaleArtifact(LOG)),
    );
}

#[test]
fn assessments_do_not_replace_required_artifact_evidence() {
    let (mut criteria, proposal, mut context) = fixture();
    criteria
        .criteria
        .get_mut(&REVIEW)
        .unwrap()
        .artifacts
        .insert(LOG);
    assert_eq!(
        validate_completion(&criteria, &proposal, &context),
        Err(CompletionError::InvalidEvidence(REVIEW_EVIDENCE)),
    );
    let observation = context.evidence.get_mut(&REVIEW_EVIDENCE).unwrap();
    observation.basis = EvidenceBasis::ArtifactInspection {
        artifacts: BTreeMap::from([(PROJECT, version(4, 11))]),
    };
    assert_eq!(
        validate_completion(&criteria, &proposal, &context),
        Err(CompletionError::MissingArtifactEvidence {
            criterion: REVIEW,
            artifact: LOG,
        }),
    );
}

#[test]
fn required_children_and_unsettled_tool_effects_prevent_completion() {
    let (criteria, proposal, mut context) = fixture();
    let child = SessionId::new();
    context.unresolved_required_children.insert(child);
    assert_eq!(
        validate_completion(&criteria, &proposal, &context),
        Err(CompletionError::UnresolvedChild(child)),
    );
    context.unresolved_required_children.clear();
    let effect = ToolInvocationId::new();
    context.unsettled_effects.insert(effect);
    assert_eq!(
        validate_completion(&criteria, &proposal, &context),
        Err(CompletionError::UnsettledEffect(effect)),
    );
}

#[test]
fn limitations_are_bounded_by_bytes_before_journaling() {
    let (criteria, mut proposal, context) = fixture();
    proposal.limitations = vec!["💡".repeat(MAX_LIMITATION_BYTES / 4 + 1)];
    assert_eq!(
        validate_completion(&criteria, &proposal, &context),
        Err(CompletionError::InvalidLimitations),
    );
    proposal.limitations = vec!["x".repeat(MAX_LIMITATION_BYTES); 5];
    assert_eq!(
        validate_completion(&criteria, &proposal, &context),
        Err(CompletionError::InvalidLimitations),
    );
}
