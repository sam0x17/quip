//! What daemon start does with a probe run that did not finish (design
//! sections 5.8 and 8.4).
//!
//! [`recovery_plan`] compares the applied generation with the probe
//! candidate. Mac rows can derive another receipt from that candidate.
//! The daemon stops the orphan engine by its recorded identity and
//! removes its generation directory, and [`recover`] restores the receipt
//! and marks the run.

use crate::capacity::{
    AppliedCapacity, CapacityReceipt, ProbeEngine, ProbePhase, ProbeRun, rollback_probe_receipt,
    write_probe_run,
};
use std::{io, path::Path};

/// How to recover one unfinished run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryPlan {
    /// The probe engine to stop if a process with its PID, start time and
    /// executable still runs, then its generation directory to remove.
    pub stop_engine: Option<ProbeEngine>,
    /// Put back the receipt the run replaced, or remove the receipt when
    /// there was none, before production launches.
    pub restore_receipt: Option<Option<CapacityReceipt>>,
    /// The run's final phase: `Interrupted`, whose measurements a later run
    /// may reuse, or `Applied` when production launched with the
    /// candidate.
    pub mark: ProbePhase,
}

/// The recovery of `run`, or `None` when it finished. A run that had not
/// stopped production needs nothing but its mark. One that was measuring,
/// deciding or restoring left an engine to stop and production to launch
/// with the receipt it had, which the run never replaced. One that was
/// applying launched the candidate only if `applied` names its receipt from
/// a launch at or after the run's last record; otherwise the previous
/// receipt is restored. A settings-only change has no candidate and
/// never replaces a receipt. Restart reads the last committed settings.
pub fn recovery_plan(run: &ProbeRun, applied: Option<&AppliedCapacity>) -> Option<RecoveryPlan> {
    plan(run, applied, None)
}

/// Include a verified derived Mac rows receipt when recovering on disk.
pub(crate) fn stored_plan(
    state: &Path,
    run: &ProbeRun,
    applied: Option<&AppliedCapacity>,
) -> Option<RecoveryPlan> {
    plan(run, applied, Some(state))
}

fn plan(
    run: &ProbeRun,
    applied: Option<&AppliedCapacity>,
    state: Option<&Path>,
) -> Option<RecoveryPlan> {
    if run.phase.is_finished() {
        return None;
    }
    let stop_engine = run
        .phase
        .production_stopped()
        .then(|| run.engine.clone())
        .flatten();
    let plan = match run.phase {
        ProbePhase::Applying if run.candidate.is_some() => {
            let launched = run.candidate.as_ref().is_some_and(|candidate| {
                applied.is_some_and(|applied| {
                    applied.applied_at_ms >= run.updated_at_ms
                        && (applied.receipt_digest.as_deref() == Some(candidate.digest().as_str())
                            || state.is_some_and(|state| {
                                crate::capacity::elastic::rows_check::applied_to(
                                    state, candidate, applied,
                                )
                            }))
                })
            });
            RecoveryPlan {
                stop_engine,
                restore_receipt: (!launched).then(|| run.previous_receipt.clone()),
                mark: if launched {
                    ProbePhase::Applied
                } else {
                    ProbePhase::Interrupted
                },
            }
        }
        _ => RecoveryPlan {
            stop_engine,
            restore_receipt: None,
            mark: ProbePhase::Interrupted,
        },
    };
    Some(plan)
}

/// Restore the receipt `plan` names and record the run's final phase. The
/// receipt is put back first, so a failure leaves the run unfinished for
/// the next start to try again.
pub fn recover(state_dir: &Path, run: &mut ProbeRun, plan: &RecoveryPlan) -> io::Result<()> {
    let superseded = match (&plan.restore_receipt, &run.candidate) {
        (Some(previous), Some(candidate)) => {
            !rollback_probe_receipt(state_dir, candidate, previous.as_ref())?
        }
        _ => false,
    };
    run.phase = plan.mark;
    run.engine = None;
    run.detail = Some(match plan.mark {
        ProbePhase::Applied => "applied before the daemon stopped".into(),
        _ if superseded => {
            "the daemon stopped during the probe. The saved measurement changed.".into()
        }
        _ => "the daemon stopped during the probe".into(),
    });
    run.updated_at_ms = run.updated_at_ms.max(crate::now_ms());
    write_probe_run(state_dir, run)
}

/// Retry the short receipt transaction, never a production launch. The
/// writer holds no lock across an await. Cancellation still needs rollback.
pub(crate) async fn wait_for_writer<T>(
    mut attempt: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    use std::time::Duration;
    let mut delay = Duration::from_millis(10);
    loop {
        match attempt() {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_millis(250));
            }
            result => return result,
        }
    }
}
