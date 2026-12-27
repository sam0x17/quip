use super::*;
use crate::capacity::{digest, probe::sample::tests::FakeProc};

const WORKER: (u32, u64) = (23, 900);

fn replies(trial: &Trial<'_>, depths: Vec<u64>) -> Vec<Reply> {
    depths
        .into_iter()
        .enumerate()
        .rev()
        .map(|(slot, input)| Reply {
            id: trial.id.clone(),
            slot: slot as u32,
            input,
        })
        .collect()
}

fn sample(trial: &mut Trial<'_>, count: u64) {
    assert!(
        trial
            .observe(WORKER, &readings(trial, count, true))
            .unwrap()
    );
}

async fn observe(trial: &mut Trial<'_>, count: u64, all_busy: bool, root: LinuxRoot) {
    let rows = readings(trial, count, all_busy);
    assert!(
        trial
            .observe_local(WORKER, &rows, Instant::now(), root, None)
            .await
            .unwrap()
    );
}

fn busy_rows(trial: &Trial<'_>, count: u64) -> Vec<serde_json::Value> {
    (0..trial.target.shape.sequences())
        .map(|id| {
            serde_json::json!({
                "id": id, "n_ctx":trial.target.backend_window, "is_processing":true, "id_task":id+1,
                "next_token":[{"n_decoded": count}]
            })
        })
        .collect()
}

fn readings(trial: &Trial<'_>, count: u64, all_busy: bool) -> Vec<u8> {
    let mut rows = busy_rows(trial, count);
    if !all_busy {
        rows[1]["is_processing"] = serde_json::json!(false);
    }
    serde_json::to_vec(&rows).unwrap()
}

pub(in crate::capacity) fn scripted(target: Target<'_>) -> Option<Proof> {
    let (mut trial, depths) = Trial::start(target, WORKER).ok()?;
    let answers = replies(&trial, depths);
    sample(&mut trial, 1);
    sample(&mut trial, 1 + MIN_JOINT);
    trial.finish(answers).unwrap()
}

fn pair() -> (Trial<'static>, Vec<u64>) {
    const KEY: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    Trial::start(
        Target {
            shape: LinuxLayout::shared(2, KvCache::Q8, 262_144).unwrap(),
            backend_window: 262_144,
            allocation_digest: KEY,
            primary_digest: KEY,
            run_id: "try-2",
        },
        WORKER,
    )
    .unwrap()
}

#[tokio::test]
async fn both_bursts_report_each_slot_and_the_total_over_the_same_counter_reads() {
    // Use the production pool shape and slot observations without allocating
    // a long recall prompt for every slot.
    let origin = Instant::now();
    let proc = FakeProc::new();
    proc.process(WORKER.0, 1, WORKER.1, "llama-server");
    for slots in [8, 16] {
        let pool = u32::from(slots) * 40_960;
        let target = Target {
            shape: LinuxLayout::shared(slots, KvCache::F16, pool).unwrap(),
            backend_window: u64::from(pool),
            ..pair().0.target
        };
        let burst = async |start: u64, seconds: u64| {
            let (mut trial, depths) = Trial::start(target, WORKER).unwrap();
            let answers = replies(&trial, depths);
            for (offset, count) in [(0, 3), (seconds, 303)] {
                let mut rows = busy_rows(&trial, count);
                if offset != 0 {
                    // Only the last slot is slower.
                    rows.last_mut().unwrap()["next_token"][0]["n_decoded"] = 259.into();
                }
                let at = origin + Duration::from_secs(start + offset);
                let bytes = serde_json::to_vec(&rows).unwrap();
                trial
                    .observe_local(WORKER, &bytes, at, proc.root(), None)
                    .await
                    .unwrap();
            }
            assert_eq!(trial.active_slots().count_ones(), u32::from(slots));
            trial.finish(answers).unwrap().unwrap()
        };
        let first = burst(0, 4).await;
        let second = burst(10, 8).await;
        let diagnostic = Diagnostic::from_trials(first, second);
        for (index, seconds) in [(0, 4), (1, 8)] {
            let rates = diagnostic.joint_decode_rates(index).unwrap();
            assert_eq!(rates.elapsed, Duration::from_secs(seconds));
            let mut expected = vec![300.0 / seconds as f64; usize::from(slots)];
            *expected.last_mut().unwrap() = 256.0 / seconds as f64;
            assert_eq!(
                rates.aggregate_tokens_per_second,
                expected.iter().sum::<f64>()
            );
            assert_eq!(rates.slot_tokens_per_second, expected);
        }
        assert!(diagnostic.joint_decode_rates(2).is_none());
    }
}

#[test]
fn untimed_recall_evidence_never_claims_decode_rates() {
    let target = pair().0.target;
    let first = scripted(target).unwrap();
    let second = scripted(target).unwrap();
    let diagnostic = Diagnostic::from_trials(first, second);
    assert!(diagnostic.joint_decode_rates(0).is_none());
    assert!(diagnostic.joint_decode_rates(1).is_none());
    assert_eq!(diagnostic.joint_decode_tokens, [vec![256; 2], vec![256; 2]]);
}

#[test]
fn reserve_outputs_and_use_the_actual_shared_pool() {
    let (_, depths) = pair();
    let usable = 262_144 - 1024 - 2 * 256;
    assert_eq!(
        depths,
        [usable * 55 / 100 - OUTPUT, usable * 40 / 100 - OUTPUT]
    );
    assert_eq!(
        targets(Layout::Fixed, KvCache::F16, 2, 131_072).unwrap(),
        [131_072 - OUTPUT; 2]
    );
    assert_eq!(
        targets(Layout::Shared, KvCache::Q8, 4, 262_144).unwrap(),
        [(262_144 - 2048) / 4 - OUTPUT; 4]
    );
    assert!(targets(Layout::Shared, KvCache::F16, 1, 262_144).is_none());
    assert!(targets(Layout::Shared, KvCache::F16, 2, 65_536).is_none());
    let (p, _) = pair();
    let mut target = p.target;
    target.backend_window /= 2;
    assert!(Trial::start(target, WORKER).is_err());
    let mut target = pair().0.target;
    target.shape.layout = Layout::Fixed;
    assert!(Trial::start(target, WORKER).is_err());
}

#[test]
fn replies_cannot_fill_another_burst_or_slot() {
    for issue in 0..6 {
        let (mut trial, depths) = pair();
        let mut answers = replies(&trial, depths);
        sample(&mut trial, 2);
        sample(&mut trial, 300);
        match issue {
            0 => answers.clear(),
            1 => answers[0].slot = answers[1].slot,
            2 => answers[0].input -= SIZING_WINDOW_TOKENS + 1,
            3 => answers[0].input += 1,
            4 => answers[0].id = pair().0.id,
            _ => assert!(trial.observe((23, 901), b"[]").is_err()),
        }
        assert!(trial.finish(answers).is_err());
    }
}

#[test]
fn distinguish_void_overlap_from_an_unrelated_or_invalid_measurement() {
    let (mut trial, depths) = pair();
    let answers = replies(&trial, depths);
    sample(&mut trial, 1);
    sample(&mut trial, MIN_JOINT);
    assert!(trial.finish(answers).unwrap().is_none());
    let (mut trial, depths) = pair();
    let mut answers = replies(&trial, depths);
    answers[1].input -= SIZING_WINDOW_TOKENS;
    sample(&mut trial, 1);
    sample(&mut trial, 1 + MIN_JOINT);
    let proof = trial.finish(answers).unwrap().unwrap();
    assert!(proof.evidence.valid(2, 262_144));
    assert!(!proof.evidence.valid(3, 262_144));
    let json = serde_json::to_string(&proof.evidence).unwrap();
    assert!(!json.contains("id_task"));
    assert!(!json.contains("try-2"));
    assert!(
        proof
            .checked("try-2", &digest(&["other"]), &digest(&["wrong"]))
            .is_none()
    );
}

#[tokio::test]
async fn only_readings_between_polls_with_every_slot_busy_count_towards_the_peak() {
    for poll_idle in [false, true] {
        let (mut trial, depths) = pair();
        let answers = replies(&trial, depths);
        let proc = FakeProc::new();
        proc.process(WORKER.0, 1, WORKER.1, "llama-server");
        // The very first and last readings are larger than either
        // reading during confirmed overlap. Neither can establish a peak.
        for (count, busy, anon) in [
            (1, false, 900),
            (2, true, 25),
            (90, true, 11),
            (300, true, 800),
        ] {
            proc.worker(WORKER.0, 1_000_000, anon, 0);
            observe(&mut trial, count, busy, proc.root()).await;
        }
        if poll_idle {
            observe(&mut trial, 320, false, proc.root()).await;
        }
        let proof = trial.finish(answers).unwrap().unwrap();
        assert_eq!(proof.busy_rss_anon_peak_bytes(), Some(25 * 1024));
    }
}

#[tokio::test]
async fn a_missing_overlap_reading_is_distinct_from_zero() {
    for present in [false, true] {
        let (mut trial, depths) = pair();
        let answers = replies(&trial, depths);
        let proc = FakeProc::new();
        proc.process(WORKER.0, 1, WORKER.1, "llama-server");
        if present {
            proc.worker(WORKER.0, 123, 0, 0);
        }
        observe(&mut trial, 1, true, proc.root()).await;
        proc.worker(WORKER.0, 123, 999, 0);
        observe(&mut trial, 300, true, proc.root()).await;
        let proof = trial.finish(answers).unwrap().unwrap();
        assert_eq!(proof.busy_rss_anon_peak_bytes(), present.then_some(0));
    }
}

#[tokio::test]
async fn losing_the_worker_during_a_memory_read_revokes_a_completed_overlap() {
    for replacement in [false, true] {
        let (mut trial, depths) = pair();
        let answers = replies(&trial, depths);
        sample(&mut trial, 1);
        sample(&mut trial, 300);
        assert!(trial.monitor.joint().is_some());
        let proc = FakeProc::new();
        if replacement {
            proc.process(WORKER.0, 1, WORKER.1 + 1, "replacement");
        }
        let rows = readings(&trial, 310, true);
        assert!(
            trial
                .observe_local(WORKER, &rows, Instant::now(), proc.root(), None)
                .await
                .is_err()
        );
        proc.process(WORKER.0, 1, WORKER.1, "llama-server");
        assert!(
            trial
                .observe_local(WORKER, &rows, Instant::now(), proc.root(), None)
                .await
                .is_err()
        );
        assert!(trial.finish(answers).is_err());
    }
}

#[tokio::test]
async fn an_idle_poll_must_still_verify_the_worker_that_completed_the_overlap() {
    let (mut trial, depths) = pair();
    let answers = replies(&trial, depths);
    let proc = FakeProc::new();
    proc.process(WORKER.0, 1, WORKER.1, "llama-server");
    observe(&mut trial, 1, true, proc.root()).await;
    observe(&mut trial, 300, true, proc.root()).await;
    assert!(trial.monitor.joint().is_some());
    proc.process(WORKER.0, 1, WORKER.1 + 1, "replacement");
    let idle = readings(&trial, 310, false);
    assert!(
        trial
            .observe_local(WORKER, &idle, Instant::now(), proc.root(), None)
            .await
            .is_err()
    );
    assert!(trial.finish(answers).is_err());
}

#[tokio::test]
async fn an_unmeasured_poll_breaks_the_memory_interval() {
    let (mut trial, depths) = pair();
    let answers = replies(&trial, depths);
    let proc = FakeProc::new();
    proc.process(WORKER.0, 1, WORKER.1, "llama-server");
    proc.worker(WORKER.0, 0, 123, 0);
    observe(&mut trial, 1, true, proc.root()).await;
    sample(&mut trial, 50);
    observe(&mut trial, 300, true, proc.root()).await;
    let proof = trial.finish(answers).unwrap().unwrap();
    assert_eq!(proof.busy_rss_anon_peak_bytes(), None);
    assert_eq!(proof.joint_decode_elapsed, None);
}

async fn measured_burst(
    polls: &devices::Polls,
    used: [u64; 2],
    mut edit: impl FnMut(u64, &mut Vec<devices::Reading>),
) -> Proof {
    use crate::capacity::probe::sample::tests::{OTHER_GPU, SELECTED};
    let (mut trial, depths) = pair();
    let answers = replies(&trial, depths);
    let proc = FakeProc::new();
    proc.process(WORKER.0, 1, WORKER.1, "llama-server");
    for (count, busy, sizes) in [
        (1, false, [9_999, 9_999]),
        (2, true, [used[0], 20]),
        (30, true, [10, used[1]]),
        (300, true, [9_999, 9_999]),
        (310, false, [9_999, 9_999]),
    ] {
        let mut cards = [SELECTED, OTHER_GPU]
            .into_iter()
            .zip(sizes)
            .map(|(id, size)| devices::Reading {
                uuid: id.into(),
                total_mib: 10_000,
                limit_mib: None,
                worker_mib: size,
                free_mib: 10_000 - size,
            })
            .collect();
        edit(count, &mut cards);
        let rows = readings(&trial, count, busy);
        trial
            .observe_local(
                WORKER,
                &rows,
                Instant::now(),
                proc.root(),
                Some((polls.begin(), cards)),
            )
            .await
            .unwrap();
    }
    trial.finish(answers).unwrap().unwrap()
}

#[tokio::test]
async fn only_confirmed_device_peaks_in_adjacent_busy_trials_show_growth() {
    let polls = devices::Polls::default();
    let before = measured_burst(&polls, [40, 90], |_, _| {}).await;
    let after = measured_burst(&polls, [30, 100], |_, _| {}).await;
    let cards = after.busy_gpu_growth_since(&before).unwrap();
    assert_eq!(cards.len(), 2);
    assert_eq!(cards[0].growth_mib(), 0);
    assert_eq!(cards[1].growth_mib(), 10);
    assert_eq!(cards[0].minimum_free_mib, 9_960);
    assert_eq!(cards[1].minimum_free_mib, 9_900);
    assert!(before.busy_gpu_growth_since(&after).is_none());
    assert!(before.busy_gpu_growth_since(&before).is_none());
    let mut latest = measured_burst(&polls, [40, 90], |_, _| {}).await;
    assert!(latest.busy_gpu_growth_since(&before).is_none());
    assert!(latest.busy_gpu_growth_since(&after).is_some());
    latest.allocation_digest = digest(&["new plan"]);
    assert!(latest.busy_gpu_growth_since(&after).is_none());
    let saved = serde_json::to_string(&latest.evidence).unwrap();
    assert!(!saved.contains("GPU-"));
    assert!(!saved.contains("worker"));
}

#[tokio::test]
async fn uncertain_gpu_readings_never_become_a_zero_growth_measurement() {
    for issue in 0..10 {
        let polls = devices::Polls::default();
        let before = measured_burst(&polls, [100, 200], |_, _| {}).await;
        let after = measured_burst(&polls, [105, 202], |count, cards| {
            if count != 30 && issue != 9 {
                return;
            }
            match issue {
                0 => cards.clear(),
                1 => cards.truncate(1),
                2 => cards[1].uuid = cards[0].uuid.to_ascii_uppercase(),
                3 => cards.swap(0, 1),
                4 => cards[0].worker_mib = 0,
                5 => cards[1].free_mib = u64::MAX,
                6 => cards[0].limit_mib = Some(1),
                7 => cards[1].total_mib += 1,
                8 => {
                    let _ = polls.begin();
                }
                _ => cards.swap(0, 1),
            }
        })
        .await;
        assert!(
            after.busy_gpu_growth_since(&before).is_none(),
            "case {issue}"
        );
    }
}

#[tokio::test]
async fn disjoint_or_interrupted_poll_sequences_cannot_show_gpu_growth() {
    let polls = devices::Polls::default();
    let first = measured_burst(&polls, [100, 120], |_, _| {}).await;
    // A failed or cancelled poll issues an ordinal but supplies no reading.
    let _ = polls.begin();
    let next = measured_burst(&polls, [101, 121], |_, _| {}).await;
    assert!(next.busy_gpu_growth_since(&first).is_none());
    let separate = devices::Polls::default();
    let other = measured_burst(&separate, [99, 123], |_, _| {}).await;
    assert!(other.busy_gpu_growth_since(&first).is_none());
}
