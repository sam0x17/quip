use super::*;
use crate::capacity::{
    ProbeStepKind, ProbeStepOutcome,
    probe::{
        ManualClock, Sampler,
        sample::tests::{GIB, GpuFrame, ROUTER, WORKER, linux_sampler, script},
    },
};
use std::fs;

/// The standard variant's Q3_K_M weights and F16 projector.
const FILE: u64 = 30_615_031_392;
/// What `fincore` found in the page cache before its cold load: 39%.
const RESIDENT: u64 = 12_080_520_800;
/// What the worker then read from storage.
const READ: u64 = 18_534_510_592;

fn cold() -> LoadPrediction {
    LoadPrediction::from_residency([(FILE, Residency::Resident(RESIDENT))])
}

fn unknown(reason: ResidencyUnknown) -> LoadPrediction {
    LoadPrediction::from_residency([(FILE, Residency::Unknown(reason))])
}

#[test]
fn a_prediction_sums_each_files_residency_and_one_unknown_file_makes_it_unknown() {
    let prediction = cold();
    assert_eq!(prediction.resident_percent(), Some(39));
    assert_eq!(prediction.kind(), PredictedLoad::Cold);
    assert_eq!(prediction.missing_bytes(), READ);

    // A split GGUF: residency adds up across files, and never counts more
    // than a file's size.
    let split = LoadPrediction::from_residency([
        (20_000_000_000, Residency::Resident(18_500_000_000)),
        (10_615_031_392, Residency::Resident(u64::MAX)),
    ]);
    assert_eq!(split.file_bytes, FILE);
    assert_eq!(split.resident_bytes, Some(29_115_031_392));
    assert_eq!(split.resident_percent(), Some(95));
    assert_eq!(split.kind(), PredictedLoad::Warm);
    let ninety = LoadPrediction::from_residency([(1_000, Residency::Resident(900))]);
    assert_eq!(ninety.kind(), PredictedLoad::Warm);
    let under = LoadPrediction::from_residency([(1_000, Residency::Resident(899))]);
    assert_eq!(under.kind(), PredictedLoad::Cold);

    let partly = LoadPrediction::from_residency([
        (20_000_000_000, Residency::Resident(20_000_000_000)),
        (
            10_615_031_392,
            Residency::Unknown(ResidencyUnknown::Unparsable),
        ),
        (1, Residency::Unknown(ResidencyUnknown::Failed)),
    ]);
    assert_eq!(
        partly,
        LoadPrediction {
            file_bytes: FILE + 1,
            resident_bytes: None,
            unknown: Some(ResidencyUnknown::Unparsable),
        }
    );
    assert_eq!(partly.resident_percent(), None);
    assert_eq!(partly.kind(), PredictedLoad::Unknown);
    // An unknown residency may have to read every byte.
    assert_eq!(partly.missing_bytes(), FILE + 1);

    // No files, or only empty ones, say nothing about the page cache: an
    // unresolved list of weight files is unknown, not warm.
    for files in [vec![], vec![(0, Residency::Resident(0))]] {
        let none = LoadPrediction::from_residency(files);
        assert_eq!(
            none,
            LoadPrediction {
                file_bytes: 0,
                resident_bytes: None,
                unknown: None,
            }
        );
        assert_eq!(
            (none.resident_percent(), none.kind()),
            (None, PredictedLoad::Unknown)
        );
    }
    // Even with a residency filled in by hand.
    let by_hand = LoadPrediction {
        file_bytes: 0,
        resident_bytes: Some(0),
        unknown: None,
    };
    assert_eq!(by_hand.kind(), PredictedLoad::Unknown);
}

#[test]
fn a_prediction_asks_fincore_about_every_weight_file() {
    let directory = tempfile::tempdir().unwrap();
    let first = directory.path().join("model 00001-of-00002.gguf");
    let second = directory.path().join("model 00002-of-00002.gguf");
    fs::write(&first, vec![0; 4_096]).unwrap();
    fs::write(&second, vec![0; 1_000]).unwrap();
    let fincore = Fincore::new(script(
        directory.path(),
        "fincore",
        "case \"$7\" in\n*00001-of-*) echo 4096 ;;\n*) echo 0 ;;\nesac\n",
    ));
    // Asked again while another test's fork still holds the fresh script
    // open for writing, which fails the run.
    let measure = |files: &[&Path]| {
        let mut prediction = LoadPrediction::measure(&fincore, files);
        for _ in 0..50 {
            if prediction.unknown != Some(ResidencyUnknown::Failed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
            prediction = LoadPrediction::measure(&fincore, files);
        }
        prediction
    };
    assert_eq!(
        measure(&[&first, &second]),
        LoadPrediction {
            file_bytes: 5_096,
            resident_bytes: Some(4_096),
            unknown: None,
        }
    );
    assert_eq!(measure(&[&first]).kind(), PredictedLoad::Warm);
    assert_eq!(measure(&[&second]).kind(), PredictedLoad::Cold);
    // A file that cannot be read makes the prediction unknown.
    let missing = directory.path().join("gone.gguf");
    assert_eq!(
        LoadPrediction::measure(&fincore, &[&first, &missing]).resident_bytes,
        None
    );
    // Without fincore, residency is unknown.
    let absent = Fincore::new(directory.path().join("no-fincore"));
    assert_eq!(
        LoadPrediction::measure(&absent, &[&first]).unknown,
        Some(ResidencyUnknown::NoTool)
    );
}

#[test]
fn a_notice_states_what_a_load_that_may_be_cold_costs() {
    let estimate = COLD_LOAD_ESTIMATE;
    assert_eq!(
        cold().notice(estimate, None).unwrap(),
        "The first load may read up to 18.5 GB from disk (about 90 s) and push other \
         processes' memory to swap."
    );
    assert_eq!(
        cold()
            .notice(Duration::from_secs(71), Some(4 * GIB))
            .unwrap(),
        "The first load may read up to 18.5 GB from disk (about 71 s) and push other \
         processes' memory to swap. The last cold load pushed 4.0 GiB to swap."
    );
    assert_eq!(
        unknown(ResidencyUnknown::NoTool)
            .notice(estimate, Some(0))
            .unwrap(),
        "Quip cannot tell how much of the weights is in the page cache (fincore is not \
         installed), so the first load may read up to 30.6 GB from disk (about 90 s) and push \
         other processes' memory to swap."
    );
    assert!(
        unknown(ResidencyUnknown::Failed)
            .notice(estimate, None)
            .unwrap()
            .contains("(fincore failed), so the first load")
    );
    let warm = LoadPrediction::from_residency([(FILE, Residency::Resident(FILE))]);
    assert_eq!(warm.notice(estimate, Some(4 * GIB)), None);
    assert_eq!(
        LoadPrediction::from_residency([])
            .notice(estimate, None)
            .unwrap(),
        "Quip cannot tell how much of the weights is in the page cache (no weight file was \
         measured), so the first load may read the weights from disk (about 90 s) and push \
         other processes' memory to swap."
    );
}

#[test]
fn a_load_was_cold_when_its_worker_read_a_tenth_of_the_files_from_storage() {
    assert_eq!(LoadKind::from_reads(READ, FILE), LoadKind::Cold);
    assert_eq!(LoadKind::from_reads(100, 1_000), LoadKind::Cold);
    assert_eq!(LoadKind::from_reads(99, 1_000), LoadKind::Warm);
    // `read_bytes` counts storage reads only, so a load from the page
    // cache reads nothing.
    assert_eq!(LoadKind::from_reads(0, FILE), LoadKind::Warm);
    assert_eq!(LoadKind::from_reads(0, 0), LoadKind::Warm);
}

#[test]
fn a_load_is_classified_from_the_workers_storage_reads_with_the_prediction_beside_it() {
    let clock = Arc::new(ManualClock::default());
    let (mut sampler, _gpus, proc) = linux_sampler(&clock, GpuFrame::idle());
    sampler.own_group(Some(ROUTER));
    proc.vmstat(10, 20);

    // fincore found 39% of the weights in the page cache.
    let meter = LoadMeter::start(cold(), sampler.sample());
    assert_eq!(meter.prediction(), &cold());
    // The router started a worker, which read 18.5 GB from storage in 71
    // seconds and pushed 4 GiB of other processes' memory to swap.
    clock.advance(Duration::from_secs(71));
    proc.process(WORKER, ROUTER, 1_000, "llama-server");
    proc.worker(WORKER, 18_100_000, 400_000, READ);
    proc.vmstat(10 + 2_840, 20 + 4 * GIB / 4_096);
    sampler.watch_worker(Some(WORKER));
    let cost = meter.finish(&sampler.sample());
    assert_eq!(
        cost,
        LoadCost {
            duration: Duration::from_secs(71),
            kind: Some(LoadKind::Cold),
            read_bytes: Some(READ),
            prediction: cold(),
            swap_in_pages: Some(2_840),
            swap_out_pages: Some(1_048_576),
        }
    );
    assert_eq!(
        cost.load(),
        ProbeLoad {
            cold: Some(true),
            read_bytes: Some(READ),
            swap_in_pages: Some(2_840),
            swap_out_pages: Some(1_048_576),
            predicted: Some(PredictedLoad::Cold),
            resident_bytes: Some(RESIDENT),
            file_bytes: Some(FILE),
        }
    );
    let mut step = ProbeStep::new(ProbeStepKind::Load, ProbeStepOutcome::Passed);
    cost.record(&mut step);
    assert_eq!(step.duration_ms, Some(71_000));
    assert_eq!(step.load, Some(cost.load()));

    // Without fincore the next load was predicted unknown, and its new
    // worker read nothing from storage: it was warm.
    let next = WORKER + 40;
    let meter = LoadMeter::start(unknown(ResidencyUnknown::NoTool), sampler.sample());
    clock.advance(Duration::from_secs(4));
    proc.remove(WORKER);
    proc.process(next, ROUTER, 9_000, "llama-server");
    proc.worker(next, 18_200_000, 400_000, 0);
    sampler.watch_worker(Some(next));
    let after = sampler.sample();
    let cost = meter.clone().finish(&after);
    assert_eq!(cost.duration, Duration::from_secs(4));
    assert_eq!(
        cost.load(),
        ProbeLoad {
            cold: Some(false),
            read_bytes: Some(0),
            swap_in_pages: Some(0),
            swap_out_pages: Some(0),
            predicted: Some(PredictedLoad::Unknown),
            resident_bytes: None,
            file_bytes: Some(FILE),
        }
    );

    // A worker whose reads cannot be read leaves the kind unknown.
    let unread = LinuxSample {
        worker: None,
        vmstat: None,
        ..after
    };
    let cost = meter.finish(&unread);
    assert_eq!((cost.kind, cost.read_bytes), (None, None));
    assert_eq!(
        cost.load(),
        ProbeLoad {
            predicted: Some(PredictedLoad::Unknown),
            file_bytes: Some(FILE),
            ..ProbeLoad::default()
        }
    );
}

#[test]
fn load_costs_start_at_90_and_5_seconds_and_take_the_last_measured_load_of_each_kind() {
    let mut costs = LoadCosts::default();
    assert_eq!(costs.estimate(PredictedLoad::Cold), Duration::from_secs(90));
    assert_eq!(
        costs.estimate(PredictedLoad::Unknown),
        Duration::from_secs(90)
    );
    assert_eq!(costs.estimate(PredictedLoad::Warm), Duration::from_secs(5));
    // The first load as predicted, then warm loads from the page cache.
    assert_eq!(
        costs.plan(PredictedLoad::Unknown, 3),
        Duration::from_secs(100)
    );
    assert_eq!(costs.plan(PredictedLoad::Warm, 3), Duration::from_secs(15));
    assert_eq!(costs.plan(PredictedLoad::Cold, 0), Duration::ZERO);

    let load = |duration, kind, prediction| LoadCost {
        duration: Duration::from_secs(duration),
        kind,
        read_bytes: None,
        prediction,
        swap_in_pages: None,
        swap_out_pages: None,
    };
    costs.record(&load(71, Some(LoadKind::Cold), cold()));
    assert_eq!(
        costs.estimate(PredictedLoad::Unknown),
        Duration::from_secs(71)
    );
    assert_eq!(costs.plan(PredictedLoad::Cold, 3), Duration::from_secs(81));
    // The measured kind decides, not the prediction.
    costs.record(&load(4, Some(LoadKind::Warm), cold()));
    assert_eq!(
        (
            costs.estimate(PredictedLoad::Cold),
            costs.estimate(PredictedLoad::Warm)
        ),
        (Duration::from_secs(71), Duration::from_secs(4))
    );
    // Without reads, the prediction decides; unknown counts as cold.
    costs.record(&load(83, None, unknown(ResidencyUnknown::NoTool)));
    assert_eq!(costs.estimate(PredictedLoad::Cold), Duration::from_secs(83));
    let warm = LoadPrediction::from_residency([(FILE, Residency::Resident(FILE))]);
    costs.record(&load(6, None, warm));
    assert_eq!(costs.plan(PredictedLoad::Cold, 2), Duration::from_secs(89));
}

#[test]
fn a_slow_mac_resume_keeps_one_deadline_from_the_start() {
    let clock = Arc::new(ManualClock::at(Duration::from_secs(3_600)));
    let mut budget = TimeBudget::mac(clock.clone());
    clock.advance(Duration::from_secs(300));
    budget.reserve_mac_refinement(Duration::from_secs(600));
    assert_eq!(budget.remaining(), Duration::from_secs(600));
    budget.reserve_mac_refinement(Duration::from_secs(601));
    assert_eq!(budget.remaining(), Duration::from_secs(40 * 60));
    assert_eq!(budget.soft_remaining(), Duration::from_secs(180));
    clock.advance(Duration::from_secs(20 * 60));
    budget.reserve_mac_refinement(Duration::from_secs(30 * 60));
    assert_eq!(budget.remaining(), Duration::from_secs(20 * 60));
    clock.advance(Duration::from_secs(20 * 60));
    assert!(budget.exhausted());
}

#[test]
fn a_time_budget_follows_its_clock() {
    let clock = Arc::new(ManualClock::at(Duration::from_secs(3_600)));
    let budget = TimeBudget::linux(clock.clone());
    assert_eq!(budget.elapsed(), Duration::ZERO);
    assert_eq!(budget.remaining(), Duration::from_secs(20 * 60));
    assert!(budget.allows(Duration::from_secs(8 * 60)));
    assert!(!budget.allows(Duration::from_secs(8 * 60 + 1)));

    // A cold load and two calibration steps later.
    clock.advance(Duration::from_secs(7 * 60));
    assert_eq!(budget.elapsed(), Duration::from_secs(7 * 60));
    assert!(budget.allows(Duration::from_secs(60)));
    assert!(!budget.allows(Duration::from_secs(61)));
    assert_eq!(budget.remaining(), Duration::from_secs(13 * 60));
    assert!(!budget.exhausted());
    clock.advance(Duration::from_secs(13 * 60 - 1));
    assert!(!budget.exhausted());
    clock.advance(Duration::from_secs(1));
    assert!(budget.exhausted());
    assert_eq!(budget.remaining(), Duration::ZERO);
    assert!(!budget.allows(Duration::ZERO));

    let mac = TimeBudget::mac(clock.clone());
    assert!(mac.allows(Duration::from_secs(8 * 60)));
    assert!(!mac.allows(Duration::from_secs(8 * 60 + 1)));
    assert_eq!(mac.remaining(), Duration::from_secs(15 * 60));
    let extended = TimeBudget::mac_extended(clock.clone());
    assert!(extended.allows(Duration::from_secs(20 * 60)));
    assert_eq!(extended.remaining(), Duration::from_secs(45 * 60));
    // One GPU keeps its budget; a split across several gets 15 minutes
    // soft and 40 hard.
    let one = TimeBudget::linux_on(clock.clone(), 1);
    assert!(one.allows(Duration::from_secs(8 * 60)));
    assert!(!one.allows(Duration::from_secs(8 * 60 + 1)));
    assert_eq!(one.remaining(), Duration::from_secs(20 * 60));
    let split = TimeBudget::linux_on(clock.clone(), 2);
    assert!(split.allows(Duration::from_secs(15 * 60)));
    assert!(!split.allows(Duration::from_secs(15 * 60 + 1)));
    assert_eq!(split.remaining(), Duration::from_secs(40 * 60));
    // A hard budget under the soft one is raised to it.
    let short = TimeBudget::new(
        clock.clone(),
        Duration::from_secs(60),
        Duration::from_secs(30),
    );
    assert_eq!(short.remaining(), Duration::from_secs(60));
}
