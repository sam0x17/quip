use super::*;
use crate::goals::{ArtifactId, CriterionId, Digest};

fn digest(byte: u8) -> Digest {
    Digest([byte; 32])
}

fn snapshot() -> ProgressSnapshot {
    ProgressSnapshot {
        artifacts: [(ArtifactId(30), Some(digest(3))), (ArtifactId(5), None)].into(),
        criteria_revision: 3,
        evidence_revisions: [(CriterionId(90), 2), (CriterionId(7), 1)].into(),
        ..ProgressSnapshot::default()
    }
}

fn ready_dependency() -> ConsumedDependencyChange {
    ConsumedDependencyChange {
        dependency: DependencyId(2),
        from: DependencyState::Waiting,
        to: DependencyState::Ready,
    }
}

#[test]
fn fingerprint_survives_serialization_and_input_order_changes() {
    let mut original = snapshot();
    let mut from_reordered_inputs = ProgressSnapshot {
        artifacts: [(ArtifactId(5), None), (ArtifactId(30), Some(digest(3)))].into(),
        criteria_revision: 3,
        evidence_revisions: [(CriterionId(7), 1), (CriterionId(90), 2)].into(),
        ..ProgressSnapshot::default()
    };
    original.tool_observations = [
        ToolObservation::Fact(digest(3)),
        ToolObservation::Effect(digest(4)),
    ]
    .into();
    from_reordered_inputs.tool_observations = [
        ToolObservation::Effect(digest(4)),
        ToolObservation::Fact(digest(3)),
    ]
    .into();
    let saved = serde_json::to_vec(&original).unwrap();
    let restored: ProgressSnapshot = serde_json::from_slice(&saved).unwrap();

    assert_eq!(restored, original);
    assert_eq!(restored.fingerprint(), from_reordered_inputs.fingerprint());
    assert_eq!(
        restored.fingerprint(),
        Digest([
            0x08, 0xdc, 0x2e, 0x0f, 0x62, 0x4e, 0xbb, 0x6a, 0xdd, 0x83, 0xba, 0x72, 0xc2, 0x77,
            0x6b, 0x54, 0x29, 0xb0, 0x00, 0x42, 0x79, 0x03, 0xb3, 0xd7, 0x70, 0xda, 0xbf, 0x59,
            0x68, 0x41, 0x5c, 0xc4,
        ])
    );
    assert!(
        !restored
            .delta_from(&from_reordered_inputs)
            .unwrap()
            .has_progress()
    );
}

#[test]
fn progress_with_scoped_ids_round_trips_inside_a_journal_event() {
    use crate::goals::{GoalEvent, WorkAvailability, WorkItemId};

    let progress = snapshot();
    let event = GoalEvent::WorkObserved {
        item: WorkItemId(1),
        progress,
        availability: WorkAvailability::Ready,
        delta: ProgressDelta::default(),
    };
    let bytes = serde_json::to_vec(&event).unwrap();
    assert_eq!(serde_json::from_slice::<GoalEvent>(&bytes).unwrap(), event);
}

#[test]
fn tracked_artifact_creation_edit_and_removal_change_progress() {
    let missing = snapshot();
    let mut created = missing.clone();
    created.artifacts.insert(ArtifactId(5), Some(digest(4)));
    let mut edited = created.clone();
    edited.artifacts.insert(ArtifactId(5), Some(digest(5)));

    for (before, after) in [
        (&missing, &created),
        (&created, &edited),
        (&edited, &missing),
    ] {
        assert_ne!(before.fingerprint(), after.fingerprint());
        assert_eq!(
            after.delta_from(before).unwrap(),
            ProgressDelta {
                artifacts: [ArtifactId(5)].into(),
                ..ProgressDelta::default()
            }
        );
    }
}

#[test]
fn registering_or_untracking_an_artifact_does_not_count_as_progress() {
    let original = snapshot();
    let mut tracked_more = original.clone();
    tracked_more.artifacts.insert(ArtifactId(9), None);
    assert!(tracked_more.delta_from(&original).is_err());
    assert!(original.delta_from(&tracked_more).is_err());

    // The identity matters even when the artifact stays missing.
    let mut replaced = original.clone();
    replaced.artifacts.remove(&ArtifactId(5));
    replaced.artifacts.insert(ArtifactId(9), None);
    assert!(replaced.delta_from(&original).is_err());
}

#[test]
fn only_forward_acceptance_revisions_count_and_evidence_must_stay_present() {
    let original = snapshot();
    let mut accepted_criteria = original.clone();
    accepted_criteria.criteria_revision += 1;
    assert_ne!(accepted_criteria.fingerprint(), original.fingerprint());
    assert_eq!(
        accepted_criteria.delta_from(&original).unwrap(),
        ProgressDelta {
            criteria_revision: true,
            ..ProgressDelta::default()
        }
    );
    assert!(original.delta_from(&accepted_criteria).is_err());

    let mut accepted_evidence = original.clone();
    accepted_evidence
        .evidence_revisions
        .insert(CriterionId(90), 3);
    assert_ne!(accepted_evidence.fingerprint(), original.fingerprint());
    assert_eq!(
        accepted_evidence.delta_from(&original).unwrap(),
        ProgressDelta {
            evidence_revisions: [CriterionId(90)].into(),
            ..ProgressDelta::default()
        }
    );
    assert!(original.delta_from(&accepted_evidence).is_err());

    accepted_evidence.evidence_revisions.remove(&CriterionId(7));
    assert!(accepted_evidence.delta_from(&original).is_err());
}

#[test]
fn accepted_observation_deltas_are_typed_and_replay_does_not_reset() {
    let original = snapshot();
    let fact = ToolObservation::Fact(digest(45));
    let effect = ToolObservation::Effect(digest(45));
    let user_decision = ConsumedDecision::User(digest(18));
    let dependency = ready_dependency();
    let child_decision = ConsumedDecision::Child {
        dependency: dependency.dependency,
        decision: digest(18),
    };
    let result = ConsumedResult {
        dependency: dependency.dependency,
        result: digest(2),
    };

    let mut observed = original.clone();
    observed.tool_observations.extend([fact, effect]);
    observed.decisions.extend([user_decision, child_decision]);
    observed.results.insert(result);
    observed.dependency_changes.insert(dependency);
    assert_ne!(observed.fingerprint(), original.fingerprint());
    // Freeze the v1 fingerprint of a snapshot with every category populated.
    assert_eq!(
        observed.fingerprint(),
        Digest([
            0x3a, 0x15, 0xb2, 0xb0, 0x53, 0x08, 0x04, 0xc9, 0x17, 0xc1, 0xf0, 0x31, 0x94, 0xa1,
            0x26, 0x7f, 0xc8, 0xec, 0xa7, 0x87, 0x0d, 0xbe, 0xbd, 0x33, 0x10, 0x89, 0x71, 0xc8,
            0xb1, 0x9c, 0x1b, 0x4d,
        ])
    );
    let delta = observed.delta_from(&original).unwrap();
    assert!(delta.has_progress());
    assert_eq!(
        delta,
        ProgressDelta {
            tool_observations: [fact, effect].into(),
            decisions: [user_decision, child_decision].into(),
            results: [result].into(),
            dependency_changes: [dependency].into(),
            ..ProgressDelta::default()
        }
    );

    let saved = serde_json::to_vec(&observed).unwrap();
    let mut restored: ProgressSnapshot = serde_json::from_slice(&saved).unwrap();
    assert_eq!(restored.fingerprint(), observed.fingerprint());
    assert!(!restored.tool_observations.insert(fact));
    assert!(!restored.tool_observations.insert(effect));
    assert!(!restored.decisions.insert(user_decision));
    assert!(!restored.decisions.insert(child_decision));
    assert!(!restored.results.insert(result));
    assert!(!restored.dependency_changes.insert(dependency));
    assert_eq!(restored.fingerprint(), observed.fingerprint());
    assert!(!restored.delta_from(&observed).unwrap().has_progress());

    // Replacing an accepted set with the last turn's facts would allow old
    // observations to become new progress on a subsequent turn.
    let removed_observations = [
        ProgressSnapshot {
            tool_observations: Default::default(),
            ..restored.clone()
        },
        ProgressSnapshot {
            decisions: Default::default(),
            ..restored.clone()
        },
        ProgressSnapshot {
            results: Default::default(),
            ..restored.clone()
        },
        ProgressSnapshot {
            dependency_changes: Default::default(),
            ..restored
        },
    ];
    for regressed in removed_observations {
        assert!(matches!(
            regressed.delta_from(&observed),
            Err(ProgressError::ObservationRemoved(_))
        ));
    }
}

#[test]
fn repeated_dependency_edges_and_unchanged_status_do_not_reset() {
    let ready = ready_dependency();
    let again_waiting = ConsumedDependencyChange {
        from: ready.to,
        to: ready.from,
        ..ready
    };
    let original = snapshot();
    let mut completed_cycle = original.clone();
    completed_cycle
        .dependency_changes
        .extend([ready, again_waiting]);
    assert!(
        completed_cycle
            .delta_from(&original)
            .unwrap()
            .has_progress()
    );

    let mut replayed = completed_cycle.clone();
    replayed.dependency_changes.extend([ready, again_waiting]);
    assert_eq!(replayed.fingerprint(), completed_cycle.fingerprint());
    assert!(
        !replayed
            .delta_from(&completed_cycle)
            .unwrap()
            .has_progress()
    );

    replayed
        .dependency_changes
        .insert(ConsumedDependencyChange {
            from: DependencyState::Waiting,
            to: DependencyState::Waiting,
            ..ready
        });
    assert_eq!(
        replayed.delta_from(&completed_cycle),
        Err(ProgressError::UnchangedDependency(ready.dependency))
    );
}

#[test]
fn controller_dependencies_lie_below_every_child_dependency() {
    for constant in [DependencyId::WORKING_DIRECTORY, DependencyId::ENVIRONMENT] {
        assert!(constant.0 < 1 << 62);
    }
    // A child's dependency is the low 64 bits of its UUIDv7 ID.
    for _ in 0..64 {
        let child = DependencyId(quip_types::SessionId::new().0.as_u128() as u64);
        assert!((1 << 63..(1 << 63) + (1 << 62)).contains(&child.0));
    }
}
