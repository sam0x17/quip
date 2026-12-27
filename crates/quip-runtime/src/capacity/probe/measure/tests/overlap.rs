//! An overlap result must never follow the dry-run or application path.

use super::*;
use crate::capacity::{
    elastic::{KvCache, Layout},
    plan::{LinuxLayout, MINIMUM_CONTEXT},
    probe::overlap::{Diagnostic, Target, tests::scripted},
    read_candidate,
};

fn diagnostic() -> Measured {
    let digest = format!("sha256:{}", "1".repeat(64));
    let target = Target {
        shape: LinuxLayout::new(2, Layout::Fixed, KvCache::F16).unwrap(),
        backend_window: MINIMUM_CONTEXT,
        run_id: "overlap",
        allocation_digest: &digest,
        primary_digest: &digest,
    };
    Measured::Overlap(Box::new(Diagnostic::from_trials(
        scripted(target).unwrap(),
        scripted(target).unwrap(),
    )))
}

struct CancelAfterMeasurement;

impl Measurement for CancelAfterMeasurement {
    async fn measure(&mut self, cx: &mut MeasureContext<'_>) -> Measured {
        cx.cancel.cancel();
        diagnostic()
    }
}

#[tokio::test]
async fn overlap_restores_the_whole_previous_plan_and_writes_only_status() {
    for (mode, measured, failure, expected) in [
        (
            ProbeMode::Overlap,
            diagnostic(),
            false,
            ProbePhase::Proposed,
        ),
        (ProbeMode::Overlap, diagnostic(), true, ProbePhase::Failed),
        (ProbeMode::Apply, diagnostic(), false, ProbePhase::Failed),
        (ProbeMode::DryRun, diagnostic(), false, ProbePhase::Failed),
        (
            ProbeMode::Overlap,
            Measured::Result(Box::new(result_with("wrong mode"))),
            false,
            ProbePhase::Failed,
        ),
    ] {
        let (_root, state) = state();
        let target = split_speed_target();
        let previous = previous_receipt(&state, &target);
        let mut trial = request("overlap", target.clone());
        trial.mode = mode;
        let run = probe_run(
            &state,
            Production {
                failed_launches: u32::from(failure),
                ..Production::default()
            },
            trial,
            &mut Scripted(measured),
            None,
        )
        .await;
        assert_eq!(
            run.production.events,
            ["drained", "stop", "launch", "reopen"]
        );
        let outcome = run.outcome;
        assert_eq!(outcome.phase, expected, "{outcome:?}");
        assert!(outcome.candidate.is_none());
        assert!(outcome.receipt.is_none());
        assert!(outcome.report.is_none());
        assert!(outcome.proposal.is_none());
        assert!(read_candidate(&state, "overlap").unwrap().is_none());
        assert!(
            read_report(&state, &target.profile.backend, &target.profile.model)
                .unwrap()
                .is_none()
        );
        assert_eq!(current_receipt(&state, &target.profile), Some(previous));
        let journal = read_probe_run(&state).unwrap().unwrap();
        assert_eq!(journal.phase, expected);
        assert!(journal.candidate.is_none());
        assert!(journal.engine.is_none());
        assert_eq!(journal.detail, outcome.detail);
        if expected == ProbePhase::Proposed {
            let detail = journal.detail.unwrap();
            assert!(detail.starts_with(quip_types::OVERLAP_DIAGNOSTIC_PREFIX));
            assert_eq!(detail.matches("256 + 256").count(), 2);
            assert_eq!(detail.matches("timing unavailable").count(), 2);
            assert!(!detail.contains("sha256"));
        }
    }
}

#[tokio::test]
async fn overlap_refuses_automatic_runs_and_checks_cancellation_after_the_last_burst() {
    let (_root, state) = state();
    let target = split_speed_target();
    let previous = previous_receipt(&state, &target);
    for trigger in [
        ProbeTrigger::Automatic,
        ProbeTrigger::Setup,
        ProbeTrigger::Explicit,
    ] {
        let mut trial = request("overlap", target.clone());
        trial.mode = ProbeMode::Overlap;
        trial.trigger = trigger;
        let run = probe_run(
            &state,
            Production::default(),
            trial,
            &mut CancelAfterMeasurement,
            None,
        )
        .await;
        if trigger == ProbeTrigger::Explicit {
            assert_eq!(run.outcome.phase, ProbePhase::Cancelled);
            assert_eq!(
                run.production.events,
                ["drained", "stop", "launch", "reopen"]
            );
        } else {
            assert_eq!(run.outcome.phase, ProbePhase::Failed);
            assert_eq!(run.production.events, ["drained", "reopen"]);
        }
        assert_eq!(
            current_receipt(&state, &target.profile).as_ref(),
            Some(&previous)
        );
        assert!(read_candidate(&state, "overlap").unwrap().is_none());
        assert!(run.outcome.report.is_none());
    }
}

#[tokio::test]
async fn overlap_retries_both_rounds_together_and_fails_if_the_result_cannot_be_saved() {
    for (failures, expected) in [(1, ProbePhase::Proposed), (2, ProbePhase::Failed)] {
        let (_root, state) = state();
        let target = split_speed_target();
        let previous = previous_receipt(&state, &target);
        let mut trial = request("overlap", target.clone());
        trial.mode = ProbeMode::Overlap;
        let mut controller = ProbeController::new(&state, Production::default());
        controller.overlap_save_failures = failures;
        let outcome = controller
            .run(trial, &mut Scripted(diagnostic()))
            .await
            .unwrap();
        assert_eq!(controller.overlap_save_failures, 0);
        assert_eq!(controller.progress().borrow().phase, Some(expected));
        assert_eq!(
            controller.into_host().events,
            ["drained", "stop", "launch", "reopen"]
        );
        assert_eq!(outcome.phase, expected);
        let journal = read_probe_run(&state).unwrap().unwrap();
        assert_eq!(journal.phase, expected);
        assert_eq!(journal.detail, outcome.detail);
        let detail = journal.detail.unwrap();
        if failures == 1 {
            assert!(detail.starts_with(quip_types::OVERLAP_DIAGNOSTIC_PREFIX));
            assert_eq!(detail.matches("256 + 256").count(), 2);
        } else {
            assert!(detail.contains("Could not save the overlap diagnostic result"));
            assert!(!detail.contains("256 + 256"));
        }
        assert!(journal.engine.is_none() && journal.candidate.is_none());
        assert_eq!(current_receipt(&state, &target.profile), Some(previous));
    }
}
