use super::*;
use crate::capacity::{
    CapacityReceipt,
    tests::{profile, state},
};

const NOW: TimestampMs = 1_796_860_800_000;
const HOUR: u64 = 60 * 60 * 1000;

fn run(phase: ProbePhase, updated_at_ms: TimestampMs) -> ProbeRun {
    ProbeRun {
        schema_version: CAPACITY_RECORD_SCHEMA_VERSION,
        run_id: "r1".into(),
        phase,
        backend: "omlx".into(),
        model: "qwen4-abliterated".into(),
        started_at_ms: updated_at_ms - HOUR,
        updated_at_ms,
        engine: None,
        previous_receipt: None,
        candidate: None,
        detail: None,
        measurements: None,
    }
}

fn due(
    mode: AutoProbe,
    inhibited: bool,
    lookup: &ReceiptLookup,
    last_run: Option<&ProbeRun>,
    last_automatic: Option<TimestampMs>,
) -> Result<(), AutoProbeSkip> {
    auto_probe_due(&AutoProbeInputs {
        mode,
        inhibited,
        lookup,
        last_run,
        last_automatic,
        now: NOW,
    })
}

/// Only `idle` starts a probe, only for a missing, stale or unreadable
/// receipt, never while the engine is inhibited, and not within a day of
/// a deferral or of the last automatic attempt.
#[test]
fn an_automatic_probe_is_due_only_in_idle_mode_for_an_unmeasured_host() {
    let missing = ReceiptLookup::Missing;
    let receipt = CapacityReceipt::new(profile(), 262_144, NOW - 48 * HOUR, "probe");
    let stale = ReceiptLookup::Stale {
        receipt: receipt.clone(),
        changed: Default::default(),
    };
    let invalid = ReceiptLookup::Invalid("unreadable".into());
    for lookup in [&missing, &stale, &invalid] {
        assert_eq!(due(AutoProbe::Idle, false, lookup, None, None), Ok(()));
        assert_eq!(
            due(AutoProbe::Prompt, false, lookup, None, None),
            Err(AutoProbeSkip::NotIdleMode)
        );
        assert_eq!(
            due(AutoProbe::Off, false, lookup, None, None),
            Err(AutoProbeSkip::NotIdleMode)
        );
        assert_eq!(
            due(AutoProbe::Idle, true, lookup, None, None),
            Err(AutoProbeSkip::Inhibited)
        );
    }
    for lookup in [
        ReceiptLookup::Matched(receipt.clone()),
        ReceiptLookup::BelowMinimum(receipt),
    ] {
        assert_eq!(
            due(AutoProbe::Idle, false, &lookup, None, None),
            Err(AutoProbeSkip::Measured)
        );
    }

    // A deferral of any probe holds the next automatic one for a day.
    let deferred = run(ProbePhase::Deferred, NOW - 23 * HOUR);
    assert_eq!(
        due(AutoProbe::Idle, false, &missing, Some(&deferred), None),
        Err(AutoProbeSkip::RecentDeferral)
    );
    let old_deferral = run(ProbePhase::Deferred, NOW - 25 * HOUR);
    assert_eq!(
        due(AutoProbe::Idle, false, &missing, Some(&old_deferral), None),
        Ok(())
    );
    let failed = run(ProbePhase::Failed, NOW - HOUR);
    assert_eq!(
        due(AutoProbe::Idle, false, &missing, Some(&failed), None),
        Ok(())
    );
    // So does the last automatic attempt, however it ended.
    assert_eq!(
        due(
            AutoProbe::Idle,
            false,
            &missing,
            Some(&failed),
            Some(NOW - HOUR)
        ),
        Err(AutoProbeSkip::RecentAttempt)
    );
    assert_eq!(
        due(
            AutoProbe::Idle,
            false,
            &missing,
            None,
            Some(NOW - 25 * HOUR)
        ),
        Ok(())
    );
    // A clock that went back does not hold it forever.
    assert_eq!(
        due(AutoProbe::Idle, false, &missing, None, Some(NOW + HOUR)),
        Ok(())
    );
}

#[test]
fn the_automatic_probe_record_round_trips_and_refuses_unknown_fields() {
    let (_root, state) = state();
    assert_eq!(read_auto_probe(&state).unwrap(), None);
    let record = AutoProbeRecord::new("r1", "omlx", "qwen4-abliterated", NOW);
    write_auto_probe(&state, &record).unwrap();
    assert_eq!(read_auto_probe(&state).unwrap(), Some(record));
    std::fs::write(
        state.join(RECEIPT_DIRECTORY).join(AUTO_PROBE_FILE),
        br#"{"schema_version":1,"run_id":"r1","backend":"omlx","model":"m","started_at_ms":1,"later":true}"#,
    )
    .unwrap();
    assert!(read_auto_probe(&state).is_err());
}
