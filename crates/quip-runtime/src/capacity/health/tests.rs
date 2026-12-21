use super::*;
use std::{
    os::unix::fs::PermissionsExt,
    sync::atomic::{AtomicU64, Ordering},
};

const HOUR: u64 = 60 * 60 * 1000;
const START: u64 = 1_796_774_400_000;

fn digest(byte: char) -> String {
    format!("sha256:{}", byte.to_string().repeat(64))
}

fn applied(receipt: Option<String>, context_tokens: u64) -> AppliedCapacity {
    AppliedCapacity {
        schema_version: CAPACITY_RECORD_SCHEMA_VERSION,
        applied_at_ms: START,
        backend: "llama.cpp".into(),
        model: "qwen4-abliterated".into(),
        receipt_digest: receipt,
        worker: None,
        context_tokens,
        instances: 1,
        automatic: true,
        reason: "measured on 2026-12-09".into(),
        gpus: Vec::new(),
        models: Vec::new(),
    }
}

struct Clock(Arc<AtomicU64>);

impl Clock {
    fn new() -> (Self, HealthClock) {
        let now = Arc::new(AtomicU64::new(START));
        let read = now.clone();
        (Self(now), Arc::new(move || read.load(Ordering::SeqCst)))
    }

    fn advance(&self, ms: u64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
}

fn state_dir() -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state with spaces");
    crate::settings::filesystem::Directory::create(&state).unwrap();
    (root, state)
}

/// Two capacity errors within 24 hours at or below 90% of the ceiling cap
/// the ceiling at 90% of the smallest failing prompt, with the design's
/// notice. Larger prompts and older errors do not count, and the cap only
/// lowers.
#[test]
fn two_errors_below_the_ceiling_cap_it_until_the_next_launch() {
    let (_root, state) = state_dir();
    let (clock, read) = Clock::new();
    let monitor = HealthMonitor::with_clock(Some(&state), read.clone());
    monitor.launched(&applied(Some(digest('a')), 589_824), Some(589_824));
    assert_eq!(monitor.status(), None);

    // At 95% of the ceiling the prompt, not the ceiling, is too large.
    monitor.capacity_error(560_000, CapacityErrorKind::MemoryAdmission, None);
    monitor.capacity_error(412_000, CapacityErrorKind::MemoryAdmission, None);
    assert_eq!(monitor.cap(), None, "one error below the ceiling");
    clock.advance(25 * HOUR);
    monitor.capacity_error(450_000, CapacityErrorKind::ContextOverflow, None);
    assert_eq!(monitor.cap(), None, "the first is more than 24 h old");
    clock.advance(HOUR);
    monitor.capacity_error(430_000, CapacityErrorKind::MemoryAdmission, None);
    assert_eq!(monitor.cap(), Some(387_000));
    let health = monitor.status().unwrap();
    assert_eq!(health.cap_tokens, Some(387_000));
    assert_eq!(
        health.cap_notice.as_deref(),
        Some(
            "Capacity errors at 430,000 tokens (2 in 24 h); the measured ceiling may be too high \
             for current memory use. Choose a lower ceiling in /model."
        )
    );
    // A larger failing prompt never raises the cap.
    monitor.capacity_error(500_000, CapacityErrorKind::MemoryAdmission, None);
    assert_eq!(monitor.cap(), Some(387_000));
    assert_eq!(
        monitor.status().unwrap().cap_notice.unwrap(),
        "Capacity errors at 430,000 tokens (3 in 24 h); the measured ceiling may be too high \
         for current memory use. Choose a lower ceiling in /model."
    );

    // The record holds sizes and kinds only, owner-only.
    let record = read_health(&state, "llama.cpp", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    assert_eq!(record.receipt_digest, Some(digest('a')));
    assert_eq!(record.errors.len(), 5);
    assert_eq!(record.errors[3].ceiling_tokens, 589_824);
    let path = health_path(&state, "llama.cpp", "qwen4-abliterated");
    assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);

    // The next launch of the same receipt, as after `quip engine restart`
    // or a daemon restart, clears the cap but keeps the history.
    monitor.launched(&applied(Some(digest('a')), 589_824), Some(589_824));
    assert_eq!(monitor.cap(), None);
    assert_eq!(monitor.status(), None);
    let restarted = HealthMonitor::with_clock(Some(&state), read);
    restarted.launched(&applied(Some(digest('a')), 589_824), Some(589_824));
    assert_eq!(restarted.cap(), None);
    // Within the window, one more error sets it again from the record.
    restarted.capacity_error(440_000, CapacityErrorKind::MemoryAdmission, None);
    assert_eq!(restarted.cap(), Some(387_000));

    // A new receipt starts the record again.
    restarted.launched(&applied(Some(digest('b')), 622_592), Some(622_592));
    assert_eq!(restarted.cap(), None);
    let record = read_health(&state, "llama.cpp", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    assert_eq!(record.receipt_digest, Some(digest('b')));
    assert!(record.errors.is_empty());
    restarted.capacity_error(440_000, CapacityErrorKind::MemoryAdmission, None);
    assert_eq!(restarted.cap(), None);
}

/// Three loads within 24 hours that did not land on the GPU while no other
/// compute job ran mark the receipt suspect, which lasts across restarts
/// until a new receipt. Loads beside another job do not count.
#[test]
fn three_unexplained_degraded_loads_mark_the_receipt_suspect() {
    let (_root, state) = state_dir();
    let (clock, read) = Clock::new();
    let monitor = HealthMonitor::with_clock(Some(&state), read.clone());
    monitor.launched(&applied(Some(digest('a')), 184_320), Some(184_320));
    monitor.degraded_load(PlacementVerdict::Spilled, 184_320, false, None);
    monitor.degraded_load(PlacementVerdict::Spilled, 184_320, true, None);
    monitor.degraded_load(PlacementVerdict::Unknown, 184_320, false, None);
    assert_eq!(monitor.status(), None);
    clock.advance(HOUR);
    monitor.degraded_load(PlacementVerdict::Spilled, 184_320, false, None);
    let suspect = monitor.status().unwrap().suspect.unwrap();
    assert_eq!(
        suspect,
        "3 llama.cpp loads in 24 hours did not land entirely on the GPU while no other GPU job \
         ran, so the measured capacity may no longer fit this GPU; a driver or desktop change may \
         have taken GPU memory. Run /probe to measure it again."
    );

    let restarted = HealthMonitor::with_clock(Some(&state), read);
    restarted.launched(&applied(Some(digest('a')), 184_320), Some(184_320));
    assert_eq!(restarted.status().unwrap().suspect, Some(suspect));
    restarted.launched(&applied(Some(digest('c')), 184_320), Some(184_320));
    assert_eq!(restarted.status(), None);
}

/// A generation split across several GPUs says the GPUs in its suspect
/// notice; the record, which is the receipt's, is the same.
#[test]
fn a_split_s_suspect_notice_names_the_gpus() {
    let (_root, state) = state_dir();
    let (_clock, read) = Clock::new();
    let monitor = HealthMonitor::with_clock(Some(&state), read.clone());
    let mut split = applied(Some(digest('a')), 933_888);
    split.gpus = vec![
        "gpu-ce7fc115-a5a0-e854-7230-66f5e1a81583".into(),
        "gpu-e97ced9a-8975-3c69-2ee4-b5506c58b591".into(),
    ];
    monitor.launched(&split, Some(933_888));
    for _ in 0..SUSPECT_LOADS {
        monitor.degraded_load(PlacementVerdict::Unknown, 933_888, false, None);
    }
    assert_eq!(
        monitor.status().unwrap().suspect.as_deref(),
        Some(
            "3 llama.cpp loads in 24 hours did not land entirely on the GPUs while no other GPU \
             job ran, so the measured capacity may no longer fit these GPUs; a driver or desktop \
             change may have taken GPU memory. Run /probe to measure it again."
        )
    );
    // The same receipt launched on one GPU says the GPU.
    let restarted = HealthMonitor::with_clock(Some(&state), read);
    restarted.launched(&applied(Some(digest('a')), 933_888), Some(933_888));
    assert!(
        restarted
            .status()
            .unwrap()
            .suspect
            .unwrap()
            .contains("entirely on the GPU while")
    );
}

/// A kept degraded load shows its notice until a load lands on the GPU or
/// the engine launches again.
#[test]
fn a_kept_degraded_load_shows_until_a_full_load() {
    let monitor = HealthMonitor::in_memory();
    monitor.launched(&applied(None, 184_320), None);
    monitor.degraded_load(
        PlacementVerdict::Spilled,
        262_144,
        false,
        Some("kept".into()),
    );
    assert_eq!(monitor.status().unwrap().degraded.as_deref(), Some("kept"));
    monitor.full_load(None);
    assert_eq!(monitor.status(), None);
    monitor.degraded_load(
        PlacementVerdict::Spilled,
        262_144,
        false,
        Some("kept".into()),
    );
    monitor.launched(&applied(None, 184_320), None);
    assert_eq!(monitor.status(), None);
}

/// A split load whose pipeline parallelism llama.cpp turned off shows its
/// notice until a load keeps it, a degraded load replaces it, or the engine
/// launches again. It never counts as a degraded load.
#[test]
fn a_pipeline_fallback_shows_until_a_load_keeps_parallelism() {
    let monitor = HealthMonitor::in_memory();
    monitor.launched(&applied(Some(digest('a')), 831_488), Some(765_952));
    monitor.full_load(Some("fell back".into()));
    let status = monitor.status().unwrap();
    assert_eq!(status.pipeline_off.as_deref(), Some("fell back"));
    assert_eq!(status.degraded, None);
    assert!(monitor.record().unwrap().loads.is_empty());
    monitor.full_load(None);
    assert_eq!(monitor.status(), None);
    monitor.full_load(Some("fell back".into()));
    monitor.degraded_load(
        PlacementVerdict::Spilled,
        831_488,
        false,
        Some("kept".into()),
    );
    let status = monitor.status().unwrap();
    assert_eq!(status.pipeline_off, None);
    assert_eq!(status.degraded.as_deref(), Some("kept"));
    monitor.full_load(Some("fell back".into()));
    monitor.launched(&applied(Some(digest('a')), 831_488), Some(765_952));
    assert_eq!(monitor.status(), None);
}

/// A load `allow_partial_offload` kept at a context pinned above the
/// receipt's full-offload measurement spills by design: it shows its notice
/// but never marks the receipt suspect, however often it reloads. Without a
/// measurement a kept load is expected too. A kept load at or below the
/// measurement, and any load that was not kept, still counts.
#[test]
fn kept_loads_above_the_full_offload_measurement_never_mark_it_suspect() {
    let monitor = HealthMonitor::in_memory();
    monitor.launched(&applied(Some(digest('a')), 262_144), Some(184_320));
    for _ in 0..4 {
        monitor.degraded_load(
            PlacementVerdict::Spilled,
            262_144,
            false,
            Some("kept".into()),
        );
    }
    let status = monitor.status().unwrap();
    assert_eq!(status.degraded.as_deref(), Some("kept"));
    assert_eq!(status.suspect, None);
    let record = monitor.record().unwrap();
    assert_eq!(record.loads.len(), 4);
    assert!(record.loads.iter().all(|load| load.kept && load.expected));
    assert_eq!(record.unexplained_loads(START), 0);
    // The expectation is only written when it holds, so the record reads
    // as before for any other load.
    let text = serde_json::to_string(&record).unwrap();
    assert_eq!(text.matches("\"expected\":true").count(), 4, "{text}");

    let unmeasured = HealthMonitor::in_memory();
    unmeasured.launched(&applied(None, 262_144), None);
    for _ in 0..3 {
        unmeasured.degraded_load(
            PlacementVerdict::Spilled,
            262_144,
            false,
            Some("kept".into()),
        );
    }
    assert_eq!(unmeasured.status().unwrap().suspect, None);

    // At the measured ceiling the load should have fit.
    let at_ceiling = HealthMonitor::in_memory();
    at_ceiling.launched(&applied(Some(digest('a')), 184_320), Some(184_320));
    for load in 1..=3 {
        at_ceiling.degraded_load(
            PlacementVerdict::Unknown,
            184_320,
            false,
            Some("kept".into()),
        );
        assert_eq!(
            at_ceiling.status().unwrap().suspect.is_some(),
            load == 3,
            "load {load}"
        );
    }
    let record = at_ceiling.record().unwrap();
    assert!(record.loads.iter().all(|load| load.kept && !load.expected));
    assert!(!serde_json::to_string(&record).unwrap().contains("expected"));
}

/// Without a launched generation nothing is recorded, the lists stay
/// bounded, and a record this build cannot read is replaced at launch.
#[test]
fn health_records_are_bounded_and_replace_what_they_cannot_read() {
    let (_root, state) = state_dir();
    let (_clock, read) = Clock::new();
    let monitor = HealthMonitor::with_clock(Some(&state), read);
    monitor.capacity_error(1_000, CapacityErrorKind::MemoryAdmission, None);
    assert!(
        read_health(&state, "llama.cpp", "qwen4-abliterated")
            .unwrap()
            .is_none()
    );

    let path = health_path(&state, "llama.cpp", "qwen4-abliterated");
    crate::settings::filesystem::Directory::create(path.parent().unwrap())
        .unwrap()
        .write(
            path.file_name().unwrap().to_str().unwrap(),
            br#"{"schema_version":1,"backend":"llama.cpp","model":"qwen4-abliterated","later":1}"#,
            || Ok(()),
        )
        .unwrap();
    assert!(read_health(&state, "llama.cpp", "qwen4-abliterated").is_err());
    monitor.launched(&applied(None, 184_320), None);
    for _ in 0..40 {
        monitor.capacity_error(200_000, CapacityErrorKind::MemoryAdmission, None);
        monitor.degraded_load(PlacementVerdict::Spilled, 184_320, true, None);
    }
    let record = read_health(&state, "llama.cpp", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    assert_eq!(record.errors.len(), MAX_HEALTH_ENTRIES);
    assert_eq!(record.loads.len(), MAX_HEALTH_ENTRIES);
    // The cap never goes below the minimum supported ceiling.
    let mut small = HealthRecord::new("llama.cpp", "qwen4-abliterated", None);
    for at_ms in [START, START + 1] {
        small.push_error(CapacityError {
            at_ms,
            kind: CapacityErrorKind::MemoryAdmission,
            prompt_tokens: 20_000,
            ceiling_tokens: 184_320,
        });
    }
    assert_eq!(small.cap(START + 1).unwrap().tokens, 32_768);
}

#[test]
fn a_shared_window_above_auto_can_trigger_a_partial_health_cap() {
    let monitor = HealthMonitor::in_memory();
    monitor.launched(&applied(None, 262_144), None);
    for _ in 0..2 {
        monitor.capacity_error_at(
            400_000,
            CapacityErrorKind::ContextOverflow,
            Some(RunId::new()),
            657_152,
        );
    }
    assert_eq!(monitor.cap(), Some(360_000));
}

/// A run counts once: however many of its turns fail, only its first
/// capacity error is recorded, so one bad moment in one run never sets the
/// cap. A second run's error does.
#[test]
fn a_run_counts_once_toward_the_cap() {
    let monitor = HealthMonitor::in_memory();
    monitor.launched(&applied(Some(digest('a')), 589_824), Some(589_824));
    let (first, second) = (RunId::new(), RunId::new());
    monitor.capacity_error(400_000, CapacityErrorKind::MemoryAdmission, Some(first));
    monitor.capacity_error(100_000, CapacityErrorKind::MemoryAdmission, Some(first));
    assert_eq!(monitor.cap(), None);
    assert_eq!(monitor.record().unwrap().errors.len(), 1);
    monitor.capacity_error(380_000, CapacityErrorKind::MemoryAdmission, Some(second));
    assert_eq!(monitor.cap(), Some(342_000));
    assert_eq!(monitor.record().unwrap().errors.len(), 2);
}

#[test]
fn a_second_model_keeps_only_its_own_receipt_history() {
    let (_root, state) = state_dir();
    let (clock, read) = Clock::new();
    let primary = HealthMonitor::with_clock(Some(&state), read);
    let model = "qwen4-standard";
    let limits = crate::capacity::ContextCapacity::configured(262_144);
    let mut launch =
        applied(Some(digest('a')), 589_824).serving(vec![crate::capacity::AppliedModel {
            model: model.into(),
            receipt_digest: Some(digest('b')),
            worker: None,
            context_tokens: limits.limit,
            instances: 1,
            automatic: true,
            reason: "second measurement".into(),
        }]);
    primary.launched(&launch, Some(589_824));
    let open = |launch: &AppliedCapacity| {
        HealthMonitor::for_other(Some(&primary), Some(launch), model, &limits)
    };
    let second = open(&launch);
    // A large request near the second model's own maximum does not
    // lower it, even though it is far below the primary's limit.
    for _ in 0..2 {
        second.capacity_error(251_000, CapacityErrorKind::MemoryAdmission, None);
    }
    assert_eq!(second.cap(), None);
    for _ in 0..2 {
        second.capacity_error(100_000, CapacityErrorKind::MemoryAdmission, None);
    }
    assert_eq!(second.cap(), Some(90_000));
    assert_eq!(primary.status(), None);
    assert!(primary.record().unwrap().errors.is_empty());
    let restarted = open(&launch);
    assert_eq!(restarted.cap(), None);
    let saved = restarted.record().unwrap();
    assert_eq!(saved.model, model);
    assert_eq!(saved.receipt_digest, Some(digest('b')));
    assert_eq!(saved.errors.len(), 4);
    clock.advance(HOUR);
    // A preview without an applied measurement must not replace the file.
    let preview = HealthMonitor::for_other(Some(&primary), None, model, &limits);
    preview.capacity_error(50_000, CapacityErrorKind::ContextOverflow, None);
    assert_eq!(open(&launch).record().unwrap(), saved);
    let mut candidate = launch.clone();
    candidate.models[0].receipt_digest = Some(digest('c'));
    // A failed new router drops its pending monitor. Rolling back to
    // the previous GPU selection still finds all four recorded errors.
    let failed = HealthMonitor::pending_other(Some(&primary), Some(&candidate), model);
    assert_eq!(failed.record(), None);
    drop(failed);
    assert_eq!(open(&launch).record().unwrap(), saved);
    launch = candidate;
    assert!(open(&launch).record().unwrap().errors.is_empty());
    assert_eq!(primary.record().unwrap().receipt_digest, Some(digest('a')));
}

#[test]
fn shared_events_survive_relaunch_without_setting_a_token_cap() {
    let (_root, state) = state_dir();
    let (clock, read) = Clock::new();
    let monitor = HealthMonitor::with_clock(Some(&state), read.clone());
    let mut launch = applied(Some(digest('a')), 65_536);
    launch.backend = "omlx".into();
    monitor.launched(&launch, None);
    let empty = monitor.record().unwrap();
    assert!(
        serde_json::to_value(&empty)
            .unwrap()
            .get("pool_events")
            .is_none()
    );
    for _ in 0..MAX_HEALTH_ENTRIES {
        monitor.pool_event(PoolEventKind::Pressure);
        clock.advance(1);
    }
    monitor.pool_event(PoolEventKind::Orphaned);
    let saved = read_health(&state, &launch.backend, &launch.model)
        .unwrap()
        .unwrap();
    assert_eq!(saved.pool_events.len(), MAX_HEALTH_ENTRIES);
    assert_eq!(saved.pool_events.first().unwrap().at_ms, START + 1);
    assert_eq!(
        saved.pool_events.last().unwrap().kind,
        PoolEventKind::Orphaned
    );
    assert!(saved.errors.is_empty());
    assert_eq!(monitor.status(), None);
    let again = HealthMonitor::with_clock(Some(&state), read);
    again.launched(&launch, None);
    assert_eq!(again.status(), None);
    assert_eq!(again.record().unwrap(), saved);
    launch.receipt_digest = Some(digest('b'));
    again.launched(&launch, None);
    assert!(again.record().unwrap().pool_events.is_empty());
}
