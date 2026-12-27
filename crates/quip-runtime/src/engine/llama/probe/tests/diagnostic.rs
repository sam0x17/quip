use super::*;
use crate::{
    capacity::{
        elastic::{KvCache, Layout},
        plan::LinuxLayout,
        probe::{ProbeCancel, StartedEngine, Watched, overlap::Target},
    },
    engine::llama::fake_router::{FREE_AFTER_MIB, MODEL, prompt_tokens},
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

fn target(shape: LinuxLayout) -> Target<'static> {
    const KEY: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    Target {
        run_id: "replay",
        primary_digest: KEY,
        allocation_digest: KEY,
        shape,
        backend_window: shape.shared_pool().map(u64::from).unwrap_or(40_960),
    }
}

fn fixed() -> Target<'static> {
    target(LinuxLayout::new(2, Layout::Fixed, KvCache::F16).unwrap())
}

fn rows(target: Target<'_>, task: u64, busy: u8, count: u64) -> Value {
    Value::Array(
        (0..target.shape.sequences())
            .map(|id| {
                json!({
                    "id":id, "n_ctx":target.backend_window, "is_processing":id<busy,
                    "id_task":task+u64::from(id), "next_token":[{"n_decoded":count}]
                })
            })
            .collect(),
    )
}

async fn loaded(target: Target<'_>, capped: bool) -> Harness {
    let limits = [None, capped.then_some(WORKER_MIB + 16)];
    let mut harness = staged(target, limits, Some(expected_total(target))).await;
    harness.oracle.ready_to_count().await.unwrap();
    let warmup = harness.prompt(4_096).await;
    harness.oracle.load(&warmup).await.unwrap();
    harness
        .fake
        .with(|state| state.slots = rows(target, 0, 0, 0));
    harness
}

// Derive the simulated worker's numbers independently of the code that
// checks them. Fixed slots split the allocation, shared slots see it all.
fn expected_total(target: Target<'_>) -> u64 {
    match target.shape.layout {
        Layout::Fixed => target.backend_window * u64::from(target.shape.sequences()),
        Layout::Shared => target.backend_window,
    }
}

fn properties(target: Target<'_>) -> Value {
    json!({
        "model_alias": MODEL,
        "total_slots": target.shape.sequences(),
        "endpoint_slots": true,
        "is_sleeping": false,
        "default_generation_settings": {"n_ctx": target.backend_window},
    })
}

async fn staged(target: Target<'_>, limits: [Option<u64>; 2], reported: Option<u64>) -> Harness {
    let window = match target.shape.layout {
        Layout::Shared => target.backend_window / u64::from(target.shape.sequences()),
        Layout::Fixed => target.backend_window,
    };
    let prepared = crate::engine::llama::staging::split_fixture(window as u32, target.shape);
    let need = ProbeNeed::staged(prepared.pool.unwrap());
    with_budget(target, limits, reported, need).await
}

async fn with_budget(
    target: Target<'_>,
    limits: [Option<u64>; 2],
    reported: Option<u64>,
    need: ProbeNeed,
) -> Harness {
    let total = expected_total(target);
    let mut harness = Harness::split_with(total, |gpus| {
        for (gpu, limit) in gpus.iter_mut().zip(limits) {
            gpu.limit_mib = limit;
        }
    })
    .await;
    harness.oracle.gpu.as_mut().unwrap().1 = need;
    // Five attention blocks on each card. The two recurrent states have
    // different sizes even though this split has equal attention counts.
    harness.fake.with(|state| {
        state.properties = properties(target);
        state.margin.as_mut().unwrap().1["n_ctx"] = json!(reported);
        let devices = &mut state.memory.as_mut().unwrap()["devices"];
        for (gpu, bytes) in [33_226_752u64, 32_931_840].into_iter().enumerate() {
            let recurrent = bytes * u64::from(target.shape.sequences());
            devices[gpu]["context"] = json!(recurrent + total * 12_800);
        }
    });
    harness
}

async fn stop(fake: &FakeRouter) {
    fake.control().unload(MODEL).await.unwrap();
    fake.wait_for("unloaded").await;
}

enum SecondBurst<'a> {
    Run,
    Cancel(&'a ProbeCancel),
    ChangeAlias,
}

fn bursts<'a>(
    fake: &'a FakeRouter,
    target: Target<'a>,
    second: SecondBurst<'a>,
) -> impl Future<Output = ()> + 'a {
    let (hold, mut calls) = mpsc::unbounded_channel();
    let (observe, mut observations) = mpsc::unbounded_channel();
    fake.with(|state| {
        state.hold_chats = Some(hold);
        state.observed_slots = Some(observe);
    });
    let count = target.shape.sequences();
    async move {
        for task in [10, 20] {
            let first = calls.recv().await.unwrap();
            assert_eq!(first.request["id_slot"], 0);
            assert_eq!(first.request["max_tokens"], 768);
            assert!(calls.is_empty());
            if task == 20
                && let SecondBurst::Cancel(cancel) = second
            {
                cancel.cancel();
                return std::future::pending().await;
            }
            fake.with(|state| state.slots = rows(target, task, 1, 1));
            let mut responses = vec![first.respond];
            let mut neighbours = Vec::new();
            for _ in 1..count {
                let next = calls.recv().await.unwrap();
                if count == 2 && target.shape.shared_pool().is_some() {
                    // Observe the uneven split on the wire, after prompt sizing.
                    let half = target.backend_window / 2;
                    assert!(prompt_tokens(&first.request) > half);
                    assert!(prompt_tokens(&next.request) < half);
                }
                neighbours.push(next.request["id_slot"].as_u64().unwrap());
                responses.push(next.respond);
            }
            neighbours.sort_unstable();
            assert_eq!(neighbours, (1..u64::from(count)).collect::<Vec<_>>());
            let end = rows(target, task, count, 300);
            fake.with(|state| {
                state.slots = rows(target, task, count, 3);
                state.after_slots = Some((end.clone(), u64::from(count)));
            });
            while observations.recv().await.unwrap() != end {}
            // A subsequent burst must use the same worker, after all
            // previous streams have returned and all slots are idle.
            fake.with(|state| {
                state.slots = rows(target, task, 0, 0);
                state.processing = 0;
                state.gpu.worker_mib = Some(WORKER_MIB - 7);
                state.more_gpus[0].worker_mib = Some(WORKER_MIB + 15);
            });
            // Change only the advertised model after observing joint
            // decoding. Finish the replies before checking the next burst.
            let changed = task == 10 && matches!(second, SecondBurst::ChangeAlias);
            if changed {
                fake.with(|state| {
                    state.properties["model_alias"] = json!("other");
                    state.hold_chats = None;
                    state.observed_slots = None;
                });
            }
            for done in responses.into_iter().rev() {
                done.send(None).unwrap();
            }
            if changed {
                return;
            }
        }
    }
}

// Keep the fake worker's control handle and process files alive after
// its session has been consumed by the two bursts.
pub(crate) struct DiagnosticRouter {
    fake: FakeRouter,
    _proc: tempfile::TempDir,
    target: Target<'static>,
}

impl LlamaOracle {
    pub(crate) fn diagnostic_target(shared_slots: Option<u8>) -> Target<'static> {
        match shared_slots {
            Some(slots) => {
                let pool = 40_960 * u32::from(slots.max(4));
                target(LinuxLayout::shared(slots, KvCache::F16, pool).unwrap())
            }
            None => fixed(),
        }
    }

    pub(crate) async fn start_fake_diagnostic(
        target: Target<'static>,
        wrong_pool: bool,
        limits: [Option<u64>; 2],
    ) -> (StartedEngine<RecallSession<Self>>, DiagnosticRouter) {
        // Each shared slot reports the whole physical pool.
        let context = expected_total(target);
        let reported = if wrong_pool {
            context * u64::from(target.shape.sequences())
        } else {
            context
        };
        let harness = staged(target, limits, Some(reported)).await;
        DiagnosticRouter::start(target, harness)
    }
}

impl DiagnosticRouter {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(super) async fn admitted(
        shape: LinuxLayout,
        limits: [Option<u64>; 2],
        need: ProbeNeed,
        choice: ChoiceCheck,
    ) -> (StartedEngine<RecallSession<LlamaOracle>>, Self) {
        // Only the fake HTTP script uses the fixture's static IDs. The
        // controller supplies its independently checked target to recall.
        let mut script = target(shape);
        if shape.layout == Layout::Fixed {
            let physical = need.pool.as_ref().unwrap().physical_tokens;
            script.backend_window = physical / u64::from(shape.sequences());
        }
        let mut harness = with_budget(script, limits, Some(expected_total(script)), need).await;
        harness.fake.with(|state| {
            state.gpu.uuid = FIXTURE_GPUS[0].into();
            state.more_gpus[0].uuid = FIXTURE_GPUS[1].into();
        });
        harness.oracle.gpu_choice = Some(choice);
        Self::start(script, harness)
    }

    fn start(
        target: Target<'static>,
        harness: Harness,
    ) -> (StartedEngine<RecallSession<LlamaOracle>>, Self) {
        let Harness {
            fake,
            _proc,
            oracle,
        } = harness;
        fake.with(|state| state.slots = rows(target, 0, 0, 0));
        let started = StartedEngine {
            session: RecallSession::new(oracle, spec()),
            processes: Watched {
                engine: Some(ROUTER_PID),
                worker: None,
            },
            identity: None,
        };
        (
            started,
            DiagnosticRouter {
                fake,
                _proc,
                target,
            },
        )
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn loads(&self) -> usize {
        self.fake.load_requests()
    }

    pub(crate) fn replay<'a>(
        &'a self,
        interrupt: Option<&'a ProbeCancel>,
    ) -> impl Future<Output = ()> + 'a {
        let second = interrupt.map_or(SecondBurst::Run, SecondBurst::Cancel);
        bursts(&self.fake, self.target, second)
    }

    pub(crate) fn slots(&self) -> Vec<Option<u64>> {
        self.fake.with(|state| {
            assert_eq!(state.load_requests, 1);
            assert_eq!(state.workers.len(), 1);
            state.chat_slots.clone()
        })
    }

    pub(crate) async fn stop(&self, ignore: bool) -> bool {
        if self.fake.status() == "unloaded" {
            return self.fake.model_pid().is_none();
        }
        self.fake.with(|state| state.ignore_unload = ignore);
        self.fake.control().unload(MODEL).await.unwrap();
        if !ignore {
            self.fake.wait_for("unloaded").await;
        }
        self.fake.status() == "unloaded" && self.fake.model_pid().is_none()
    }
}

#[tokio::test]
async fn overlap_diagnostic_compares_consecutive_busy_peaks_in_launch_order() {
    for (target, capped) in [
        (fixed(), true),
        (fixed(), false),
        (
            target(LinuxLayout::shared(4, KvCache::F16, 163_840).unwrap()),
            false,
        ),
    ] {
        let harness = loaded(target, capped).await;
        let fake = &harness.fake;
        let count = target.shape.sequences();
        let script = bursts(fake, target, SecondBurst::Run);
        let spec = spec();
        let cancel = ProbeCancel::new();
        let (result, ()) = timeout(Duration::from_secs(20), async {
            tokio::join!(
                harness.oracle.measure_overlap(target, &spec, &cancel),
                script
            )
        })
        .await
        .unwrap();
        let measurement = result.unwrap().unwrap();
        assert_eq!(
            measurement.busy_rss_anon_peak_bytes,
            [Some(390_484 * 1024); 2]
        );
        assert_eq!(
            measurement.joint_decode_tokens,
            [vec![297; count as usize], vec![297; count as usize]]
        );
        for burst in 0..2 {
            let rates = measurement.joint_decode_rates(burst).unwrap();
            let seconds = rates.elapsed.as_secs_f64();
            assert!(seconds > 0.0);
            assert_eq!(
                rates.slot_tokens_per_second,
                vec![297.0 / seconds; usize::from(count)]
            );
            assert_eq!(
                rates.aggregate_tokens_per_second,
                297.0 * f64::from(count) / seconds
            );
        }
        if capped {
            let cards = measurement.busy_gpu_growth.unwrap();
            assert_eq!(cards.len(), 2);
            assert_eq!(cards[0].growth_mib(), 0);
            assert_eq!(cards[1].growth_mib(), 15);
            assert_eq!(cards[1].minimum_free_mib, FREE_AFTER_MIB - 15);
        } else {
            assert!(measurement.busy_gpu_growth.is_none());
        }
        fake.with(|state| {
            assert_eq!(state.chats.len(), 1 + 2 * usize::from(count));
            assert_ne!(
                state.chat_markers[1],
                state.chat_markers[1 + usize::from(count)]
            );
            assert_eq!(state.load_requests, 1);
        });
        stop(fake).await;
    }
}

#[tokio::test]
async fn overlap_diagnostic_rechecks_the_worker_alias_before_the_second_burst() {
    let harness = loaded(fixed(), true).await;
    let script = bursts(&harness.fake, fixed(), SecondBurst::ChangeAlias);
    let spec = spec();
    let cancel = ProbeCancel::new();
    let (result, ()) = timeout(Duration::from_secs(20), async {
        tokio::join!(
            harness.oracle.measure_overlap(fixed(), &spec, &cancel),
            script
        )
    })
    .await
    .unwrap();
    assert!(matches!(result, Err(OracleError::Backend(_))));
    assert_eq!(
        harness.fake.with(|state| state.chat_slots.clone()),
        [None, Some(0), Some(1)]
    );
    stop(&harness.fake).await;
}

#[tokio::test]
async fn overlap_diagnostic_checks_the_staged_cold_budget_before_requesting_a_load() {
    let target = fixed();
    for issue in 0..4 {
        let mut harness = staged(target, [None; 2], Some(expected_total(target))).await;
        let need = &harness.oracle.gpu.as_ref().unwrap().1;
        let pool = need.pool.as_ref().unwrap();
        assert_eq!(need.gpu_mib, pool.free_mib);
        assert_eq!(need.reserve_mib(), 1_088);
        assert_eq!(
            need.ram_kib,
            MINIMUM_AVAILABLE_RAM_KIB + pool.host_bytes.div_ceil(1024)
        );
        harness.fake.with(|state| match issue {
            0 => state.gpu.available_ram_kib = need.ram_kib - 1,
            1 => state.gpu.idle_free_mib = need.gpu_mib[0] - 1,
            2 => state.more_gpus[0].idle_free_mib = need.gpu_mib[1] - 1,
            _ => state.more_gpus[0].limit_mib = Some(need.gpu_mib[1] - 1_089),
        });
        assert!(harness.oracle.ready_to_count().await.is_err());
        assert_eq!(harness.fake.load_requests(), 0);
    }
}

#[tokio::test]
async fn the_large_shared_pool_is_refused_before_loading_on_two_small_cards() {
    // At 40,960 tokens per slot the eight-slot fixture fits. The
    // sixteen-slot allocation needs more than either simulated card.
    let target = LlamaOracle::diagnostic_target(Some(16));
    let mut harness = staged(target, [None; 2], Some(expected_total(target))).await;
    let need = &harness.oracle.gpu.as_ref().unwrap().1.gpu_mib;
    assert_eq!(need.len(), 2);
    assert!(need.iter().all(|mib| *mib > 24_564));
    let first = need[0];
    assert!(matches!(
        harness.oracle.ready_to_count().await,
        Err(OracleError::Gpu(GpuRefusal::InsufficientVram {
            free_mib: 24_066, need_mib, ..
        })) if need_mib == first
    ));
    assert_eq!(harness.fake.load_requests(), 0);
}

#[tokio::test]
async fn overlap_diagnostic_preserves_each_cards_reserve_before_counting() {
    let target = fixed();
    for capped in [false, true] {
        let limits = [None, capped.then_some(WORKER_MIB + 16)];
        let mut harness = staged(target, limits, Some(expected_total(target))).await;
        harness.fake.with(|state| {
            state.gpu.non_compute_mib = FREE_AFTER_MIB - 1_087;
        });
        assert!(harness.oracle.ready_to_count().await.is_err());
        assert_eq!(harness.fake.load_requests(), 1);
        harness.fake.wait_for("unloaded").await;
        assert!(harness.fake.with(|state| state.chats.is_empty()));
    }
}

#[tokio::test]
async fn overlap_diagnostic_checks_the_split_and_host_before_warmup() {
    for issue in 0..3 {
        let target = fixed();
        let mut harness = staged(target, [None; 2], Some(expected_total(target))).await;
        harness.fake.with(|state| {
            let devices = &mut state.memory.as_mut().unwrap()["devices"];
            match issue {
                0 => {
                    // Preserve the total but exchange the GPU allocations.
                    let first = devices[0]["context"].take();
                    devices[0]["context"] = devices[1]["context"].take();
                    devices[1]["context"] = first;
                }
                1 => devices[2]["context"] = json!(1),
                _ => devices[1]["context"] = Value::Null,
            }
        });
        harness.oracle.ready_to_count().await.unwrap();
        let warmup = harness.prompt(4_096).await;
        let result = harness.oracle.load(&warmup).await;
        assert!(
            matches!(result, Err(OracleError::Backend(_))),
            "case {issue}"
        );
        assert!(harness.fake.with(|state| state.chats.is_empty()));
        assert!(harness.oracle.loaded_worker().is_none());
        harness.fake.wait_for("unloaded").await;
    }
}

#[tokio::test]
async fn overlap_diagnostic_requires_the_actual_allocation_before_either_burst() {
    let shared = target(LinuxLayout::shared(4, KvCache::F16, 163_840).unwrap());
    for (layout, reported) in [
        (fixed(), None),
        (fixed(), Some(40_960)),
        (shared, Some(163_840 * 4)),
    ] {
        let mut harness = staged(layout, [None, Some(WORKER_MIB + 16)], reported).await;
        harness.oracle.ready_to_count().await.unwrap();
        let warmup = harness.prompt(4_096).await;
        let result = harness.oracle.load(&warmup).await;
        assert!(matches!(result, Err(OracleError::Backend(_))));
        assert!(harness.fake.with(|state| state.chats.is_empty()));
        assert!(harness.oracle.loaded_worker().is_none());
        harness.fake.wait_for("unloaded").await;
    }
}

#[tokio::test]
async fn overlap_diagnostic_rejects_a_different_alias_or_layout_even_when_totals_match() {
    for issue in 0..5 {
        let harness = loaded(fixed(), true).await;
        harness.fake.with(|state| match issue {
            0 => state.properties["model_alias"] = json!("other"),
            1 => state.properties["total_slots"] = json!(1),
            2 => state.properties["default_generation_settings"]["n_ctx"] = json!(81_920),
            3 => state.properties["endpoint_slots"] = json!(false),
            _ => state.properties["is_sleeping"] = json!(true),
        });
        let result = harness
            .oracle
            .measure_overlap(fixed(), &spec(), &ProbeCancel::new())
            .await;
        assert!(matches!(result, Err(OracleError::Backend(_))));
        assert_eq!(harness.fake.with(|state| state.chats.len()), 1);
        stop(&harness.fake).await;
    }
}

#[tokio::test]
async fn overlap_diagnostic_refuses_unavailable_slots_or_unsafe_resources_before_sending() {
    for issue in 0..5 {
        let mut harness = loaded(fixed(), true).await;
        harness.fake.with(|state| match issue {
            0 => state.slots = rows(fixed(), 7, 1, 4),
            1 => state.deferred = 1,
            2 => state.more_gpus[0].non_compute_mib = FREE_AFTER_MIB - 1_087,
            3 => state.slots = rows(target(LinuxLayout::default()), 0, 0, 0),
            _ => harness.oracle.gpu_choice = Some(Arc::new(|| false)),
        });
        let result = harness
            .oracle
            .measure_overlap(fixed(), &spec(), &ProbeCancel::new())
            .await;
        assert!(result.is_err(), "issue {issue}");
        assert_eq!(harness.fake.with(|state| state.chats.len()), 1);
        stop(&harness.fake).await;
    }
}

#[tokio::test]
async fn overlap_diagnostic_checks_request_gauges_again_after_idle_slots() {
    let harness = loaded(fixed(), true).await;
    let (slots, metrics) = harness.fake.with(|state| {
        // Only the request gauge changes. The slot list still looks idle.
        state.after_slots = Some((state.slots.clone(), 1));
        (state.slot_reads, state.metric_reads)
    });
    let result = harness
        .oracle
        .measure_overlap(fixed(), &spec(), &ProbeCancel::new())
        .await;
    assert!(result.is_err());
    harness.fake.with(|state| {
        assert!(state.slot_reads > slots);
        assert_eq!(state.metric_reads, metrics + 2);
        assert_eq!(state.chats.len(), 1);
    });
    stop(&harness.fake).await;
}

#[tokio::test]
async fn overlap_diagnostic_reserves_split_buffers_only_at_load() {
    for available in [MINIMUM_AVAILABLE_RAM_KIB, MINIMUM_AVAILABLE_RAM_KIB - 1] {
        let harness = loaded(fixed(), true).await;
        assert!(harness.oracle.gpu.as_ref().unwrap().1.ram_kib > MINIMUM_AVAILABLE_RAM_KIB);
        harness
            .fake
            .with(|state| state.gpu.available_ram_kib = available);
        let result = harness
            .oracle
            .measure_overlap(fixed(), &spec(), &ProbeCancel::new())
            .await;
        let chats = harness.fake.with(|state| state.chats.len());
        if available == MINIMUM_AVAILABLE_RAM_KIB {
            // The fake returns the first reply without showing joint decoding.
            assert!(result.unwrap().is_none());
            assert_eq!(chats, 2);
        } else {
            assert!(matches!(
                result,
                Err(OracleError::Gpu(GpuRefusal::HostMemory {
                    need_kib: MINIMUM_AVAILABLE_RAM_KIB,
                    ..
                }))
            ));
            assert_eq!(chats, 1);
        }
        stop(&harness.fake).await;
    }
}

#[tokio::test]
async fn overlap_diagnostic_a_completed_first_stream_cannot_trigger_a_second_trial() {
    let harness = loaded(fixed(), true).await;
    // The fake sends a good reply without ever showing joint decoding.
    let result = harness
        .oracle
        .measure_overlap(fixed(), &spec(), &ProbeCancel::new())
        .await;
    assert!(result.unwrap().is_none());
    assert_eq!(
        harness.fake.with(|state| state.chat_slots.clone()),
        [None, Some(0)]
    );
    stop(&harness.fake).await;
}

#[tokio::test]
async fn overlap_diagnostic_cancellation_drops_a_held_stream_without_sending_neighbours() {
    let harness = loaded(fixed(), true).await;
    let (hold, mut calls) = mpsc::unbounded_channel();
    harness.fake.with(|state| state.hold_chats = Some(hold));
    let cancel = ProbeCancel::new();
    let held = async {
        let first = calls.recv().await.unwrap();
        cancel.cancel();
        first
    };
    let spec = spec();
    let (result, first) = timeout(Duration::from_secs(10), async {
        tokio::join!(
            harness.oracle.measure_overlap(fixed(), &spec, &cancel),
            held
        )
    })
    .await
    .unwrap();
    assert!(matches!(result, Err(OracleError::Cancelled)));
    assert_eq!(first.request["id_slot"], 0);
    assert!(calls.is_empty());
    drop(first);
    stop(&harness.fake).await;
}

#[tokio::test]
async fn overlap_diagnostic_has_one_deadline_including_preflight() {
    let mut harness = loaded(fixed(), true).await;
    harness.oracle.timing.limit = Duration::ZERO;
    let result = harness
        .oracle
        .measure_overlap(fixed(), &spec(), &ProbeCancel::new())
        .await;
    assert!(matches!(result, Err(OracleError::Backend(error)) if error.contains("timed out")));
    assert_eq!(harness.fake.with(|state| state.chats.len()), 1);
    stop(&harness.fake).await;
}
