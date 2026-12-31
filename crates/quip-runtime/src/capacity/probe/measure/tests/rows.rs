//! Receipt publication with the two real fixed-row records.

use super::*;
use crate::capacity::{
    ReceiptGuard,
    elastic::rows_check::{save_fixture, verified_rows},
};
use std::{fs, io};

const WINDOW: u64 = 729_088;

fn slots(state: &Path) -> [PathBuf; 2] {
    [0, 1].map(|slot| state.join(format!("capacity/rows-omlx-qwen4-abliterated-{slot}.json")))
}

fn seed(state: &Path, target: &CapacityTarget) -> [CapacityReceipt; 2] {
    let receipts = [1, 2].map(|time| {
        CapacityReceipt::new(target.profile.clone(), WINDOW, time, "previous measurement")
    });
    save_fixture(state, &receipts[0]);
    write_receipt(state, &receipts[0]).unwrap();
    save_fixture(state, &receipts[1]);
    receipts
}

enum RowProbe {
    Measure,
    Remove(PathBuf),
    CancelAfterSave(ProbeCancel),
}

impl Measurement for RowProbe {
    async fn measure(&mut self, cx: &mut MeasureContext<'_>) -> Measured {
        if let Self::Remove(state) = self {
            let guard = ReceiptGuard::acquire(state).unwrap();
            for path in slots(state) {
                fs::remove_file(path).unwrap();
            }
            guard.restore(cx.profile, None).unwrap();
        }
        let mut result = result_with("rows");
        result.context_tokens = WINDOW;
        result.method_summary = format!("validated {WINDOW}");
        Measured::Result(Box::new(result))
    }

    fn save_rows(&self, state: &Path, receipt: &CapacityReceipt) -> io::Result<()> {
        assert_eq!(read_probe_run(state)?.unwrap().phase, ProbePhase::Deciding);
        assert!(matches!(
            ReceiptGuard::acquire(state),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock
        ));
        save_fixture(state, receipt);
        if let Self::CancelAfterSave(cancel) = self {
            cancel.cancel();
        }
        Ok(())
    }
}

#[tokio::test]
async fn busy_and_superseded_probes_leave_both_row_records_untouched() {
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    for busy in [true, false] {
        let (_root, state) = state();
        let [previous, newer] = seed(&state, &target);
        let before = slots(&state).map(|path| fs::read(path).unwrap());
        let _held = busy.then(|| ReceiptGuard::acquire(&state).unwrap());
        let expected = if busy { &previous } else { &newer };
        let run = probe_run(
            &state,
            Production {
                replace_on_stop: (!busy).then(|| (state.clone(), newer.clone())),
                expect_on_restore: Some((state.clone(), expected.clone())),
                ..Production::default()
            },
            request("rows-conflict", target.clone()),
            &mut RowProbe::Measure,
            None,
        )
        .await;
        assert_eq!(run.outcome.phase, ProbePhase::Failed);
        assert!(run.outcome.report.is_some());
        assert!(run.production.expect_on_restore.is_none());
        assert_eq!(applied_receipt(&state, &target, 1), *expected);
        assert_eq!(slots(&state).map(|path| fs::read(path).unwrap()), before);
        let journal = read_probe_run(&state).unwrap().unwrap();
        assert_eq!(journal.previous_receipt, Some(previous));
        assert_eq!(journal.phase, ProbePhase::Failed);
    }
}

#[tokio::test]
async fn a_probe_does_not_recreate_rows_removed_during_measurement() {
    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let [previous, _] = seed(&state, &target);
    let run = probe_run(
        &state,
        Production::default(),
        request("rows-removed", target.clone()),
        &mut RowProbe::Remove(state.clone()),
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Failed);
    assert!(run.outcome.detail.unwrap().contains("measurement changed"));
    assert_eq!(current_receipt(&state, &target.profile), None);
    assert!(slots(&state).iter().all(|path| !path.try_exists().unwrap()));
    let journal = read_probe_run(&state).unwrap().unwrap();
    assert_eq!(journal.previous_receipt, Some(previous));
}

#[tokio::test]
async fn dry_run_and_candidate_install_never_publish_row_checks() {
    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let [previous, _] = seed(&state, &target);
    let before = slots(&state).map(|path| fs::read(path).unwrap());
    let mut controller = ProbeController::new(&state, Production::default());
    let mut measurement = RowProbe::Measure;
    let mut dry = request("rows-dry", target.clone());
    dry.mode = ProbeMode::DryRun;
    let result = controller.run(dry, &mut measurement).await.unwrap();
    assert_eq!(result.phase, ProbePhase::Proposed);
    assert_eq!(applied_receipt(&state, &target, 1), previous);
    assert_eq!(slots(&state).map(|path| fs::read(path).unwrap()), before);

    let candidate = result.receipt.unwrap();
    let mut install = request("rows-install", target.clone());
    install.mode = ProbeMode::Install(Box::new(candidate.clone()));
    let result = controller.run(install, &mut measurement).await.unwrap();
    assert_eq!(result.phase, ProbePhase::Applied);
    assert_eq!(applied_receipt(&state, &target, 1), candidate);
    assert!(verified_rows(&state, &candidate).is_none());
    assert_eq!(slots(&state).map(|path| fs::read(path).unwrap()), before);
}

#[tokio::test]
async fn row_publication_keeps_the_active_slot_through_rollback_and_retry() {
    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let [_, previous] = seed(&state, &target);
    write_receipt(&state, &previous).unwrap();
    let active = &slots(&state)[1];
    let before = fs::read(active).unwrap();
    for (id, phase) in [
        ("rows-cancel", ProbePhase::Cancelled),
        ("rows-refused", ProbePhase::Failed),
        ("rows-retry", ProbePhase::Applied),
    ] {
        let trial = request(id, target.clone());
        let mut measurement = if phase == ProbePhase::Cancelled {
            RowProbe::CancelAfterSave(trial.cancel.clone())
        } else {
            RowProbe::Measure
        };
        let run = probe_run(
            &state,
            Production {
                failed_launches: u32::from(phase == ProbePhase::Failed),
                expect_on_restore: (phase != ProbePhase::Applied)
                    .then(|| (state.clone(), previous.clone())),
                ..Production::default()
            },
            trial,
            &mut measurement,
            None,
        )
        .await;
        assert_eq!(run.outcome.phase, phase, "{:?}", run.outcome);
        assert!(run.production.expect_on_restore.is_none());
        let journal = read_probe_run(&state).unwrap().unwrap();
        assert_eq!(journal.previous_receipt.as_ref(), Some(&previous));
        let candidate = journal.candidate.unwrap();
        assert!(verified_rows(&state, &candidate).is_some());
        assert!(verified_rows(&state, &previous).is_some());
        assert_eq!(fs::read(active).unwrap(), before);
        let current = applied_receipt(&state, &target, 1);
        if phase == ProbePhase::Applied {
            assert_eq!(current, candidate);
            assert_eq!(run.outcome.receipt, Some(current));
        } else {
            assert_eq!(current, previous);
            assert!(run.outcome.receipt.is_none());
        }
    }
}
