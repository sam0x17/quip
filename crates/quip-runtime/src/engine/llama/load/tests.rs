use super::*;
use crate::engine::llama::{
    LlamaGate,
    fake_router::{
        FREE_AFTER_MIB, FakeProc, FakeRouter, LoadScript, MODEL, ProgressScript, ROUTER_PID,
        WORKER_MIB, alive, full_offload_memory, memory,
    },
    gpu::ComputeApp,
    idle,
    placement::{Evidence, MemoryReports, SseTask, WeightPlacement, watch_memory_reports},
};
use quip_agent::executor::InferenceGate;
use std::{
    os::unix::fs::PermissionsExt,
    sync::{Arc, atomic::AtomicBool},
};
use tokio::sync::RwLock;

const EXPECTED: WeightPlacement = WeightPlacement {
    gpu_bytes: 17_157_345_792,
    host_bytes: 29_715_747_712 - 17_644_137_984,
};
const CONTEXT: u32 = 184_320;
/// File-backed RSS after a full load and after a spilled one, in KiB.
const FULL_RSS_KIB: u64 = 576_716;
const SPILLED_RSS_KIB: u64 = 16_462_643;

fn timing() -> LoadTiming {
    LoadTiming {
        stall: Duration::from_secs(10),
        limit: Duration::from_secs(20),
        poll: Duration::from_millis(20),
        unload_timeout: Duration::from_secs(5),
        unresponsive_polls: 5,
    }
}

const PRESET: &str = "preset-digest";

/// A private directory for the fake `/proc` tree and the VRAM records.
fn private_temp() -> tempfile::TempDir {
    tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

/// A dispatch gate over the fake router, with GPU admission always granted.
struct Harness {
    fake: FakeRouter,
    gate: LlamaGate,
    _directories: Vec<tempfile::TempDir>,
    _reports: Option<SseTask>,
}

impl Harness {
    async fn cpu() -> Self {
        let fake = FakeRouter::start().await;
        let loader = Loader::new(fake.router(true), ROUTER_PID, CONTEXT, None, timing());
        Self::with_loader(fake, loader, Vec::new(), None)
    }

    /// GPU offload with the placement check, a fake `/proc` and GPU, and the
    /// event stream reader.
    async fn gpu(rss_file_kib: u64, memory: Option<serde_json::Value>) -> Self {
        Self::gpu_with(rss_file_kib, memory, timing()).await
    }

    async fn gpu_with(
        rss_file_kib: u64,
        memory: Option<serde_json::Value>,
        timing: LoadTiming,
    ) -> Self {
        Self::gpu_recorded(rss_file_kib, memory, timing, private_temp()).await
    }

    /// GPU offload whose VRAM records live in `records`.
    async fn gpu_recorded(
        rss_file_kib: u64,
        memory: Option<serde_json::Value>,
        timing: LoadTiming,
        records: tempfile::TempDir,
    ) -> Self {
        let fake = FakeRouter::start().await;
        let proc = private_temp();
        fake.with(|state| {
            state.proc = Some(FakeProc {
                root: proc.path().to_owned(),
                rss_file_kib,
            });
            state.memory = memory;
        });
        let reports = MemoryReports::new();
        let task = watch_memory_reports(fake.router(true), reports.clone());
        let placement = PlacementCheck::new(EXPECTED, reports)
            .with_proc_root(proc.path().to_owned(), Duration::from_millis(500));
        let offload = Offload {
            placement,
            gpu: fake.gpu_read(),
            expected: ExpectedVram::open(records.path(), PRESET.into(), CONTEXT),
        };
        let loader = Loader::new(
            fake.router(true),
            ROUTER_PID,
            CONTEXT,
            Some(offload),
            timing,
        );
        Self::with_loader(fake, loader, vec![proc, records], Some(task))
    }

    fn with_loader(
        fake: FakeRouter,
        loader: Loader,
        directories: Vec<tempfile::TempDir>,
        reports: Option<SseTask>,
    ) -> Self {
        let gate = LlamaGate {
            transition: Arc::new(RwLock::new(())),
            accepting: AtomicBool::new(true),
            pid: ROUTER_PID,
            owned: Arc::new(|| true),
            check_gpu: Arc::new(|_| Ok(())),
            activity: idle::Activity::new(),
            loader,
        };
        Self {
            fake,
            gate,
            _directories: directories,
            _reports: reports,
        }
    }

    async fn dispatch(&self) -> Result<(), String> {
        let _lease = self.gate.acquire()?;
        self.gate.check_dispatch().await
    }

    /// The last full load the loader has recorded.
    fn recorded(&self) -> Option<FullLoad> {
        self.gate.loader.offload.as_ref()?.expected.last()
    }
}

#[tokio::test]
async fn an_unloaded_model_is_loaded_before_dispatch_and_only_once() {
    let harness = Harness::cpu().await;
    harness.dispatch().await.unwrap();
    assert_eq!(harness.fake.status(), "loaded");
    assert_eq!(harness.fake.load_requests(), 1);
    let worker = harness.fake.model_pid().unwrap();
    assert!(alive(worker));

    harness.dispatch().await.unwrap();
    harness.fake.request().await;
    assert_eq!(harness.fake.load_requests(), 1);
    assert_eq!(harness.fake.model_pid(), Some(worker));
}

#[tokio::test]
async fn a_model_another_client_loaded_gets_no_second_load_request() {
    let harness = Harness::cpu().await;
    harness.fake.load().await;
    harness.dispatch().await.unwrap();
    assert_eq!(harness.fake.load_requests(), 1);
}

#[tokio::test]
async fn a_worker_that_exits_after_dispatch_is_not_reloaded_by_a_request() {
    let harness = Harness::cpu().await;
    harness.dispatch().await.unwrap();
    let worker = harness.fake.model_pid().unwrap();
    // The worker exits between the dispatch check and the turn's requests.
    harness.fake.control().unload(MODEL).await.unwrap();
    harness.fake.wait_for("unloaded").await;
    assert!(!alive(worker));
    let response = reqwest::Client::new()
        .post(format!(
            "http://{}/v1/chat/completions",
            harness.fake.address
        ))
        .bearer_auth(crate::engine::llama::fake_router::KEY)
        .body(serde_json::json!({"model": MODEL}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(harness.fake.model_pid(), None);
    // The next dispatch loads and checks it again.
    harness.dispatch().await.unwrap();
    assert_eq!(harness.fake.load_requests(), 2);
    assert!(alive(harness.fake.model_pid().unwrap()));
}

#[tokio::test]
async fn a_failed_load_blocks_dispatch_with_the_exit_code() {
    let harness = Harness::gpu(FULL_RSS_KIB, Some(full_offload_memory())).await;
    harness.fake.with(|state| {
        state.load = LoadScript::Fail(1);
        state.gpu.non_compute_mib = 2_048;
    });
    let error = harness.dispatch().await.unwrap_err();
    assert_eq!(
        error,
        "model name=local-qwen4 failed to load: its llama.cpp worker exited with code 1; \
         the GPU had 22,018 MiB free. The weights and the 184,320-token context must fit in \
         free GPU memory; free GPU memory or lower context_tokens"
    );
    assert_eq!(harness.fake.load_requests(), 1);

    // The next dispatch tries again once the GPU has room.
    harness.fake.with(|state| state.load = LoadScript::Succeed);
    harness.dispatch().await.unwrap();
    assert_eq!(harness.fake.load_requests(), 2);
}

#[tokio::test]
async fn a_failed_cpu_load_names_the_exit_code_without_gpu_advice() {
    let harness = Harness::cpu().await;
    harness
        .fake
        .with(|state| state.load = LoadScript::Fail(134));
    assert_eq!(
        harness.dispatch().await.unwrap_err(),
        "model name=local-qwen4 failed to load: its llama.cpp worker exited with code 134"
    );
}

#[tokio::test]
async fn a_dropped_status_connection_is_a_named_error() {
    let harness = Harness::cpu().await;
    harness.fake.with(|state| state.drop_status = true);
    assert_eq!(
        harness.dispatch().await.unwrap_err(),
        "llama.cpp stopped responding while loading local-qwen4"
    );
    assert_eq!(harness.fake.load_requests(), 0);
}

#[tokio::test]
async fn a_load_without_progress_is_unloaded_after_the_stall_timeout() {
    let fake = FakeRouter::start().await;
    fake.with(|state| state.load = LoadScript::Stuck);
    let timing = LoadTiming {
        stall: Duration::from_secs(1),
        ..timing()
    };
    // Without GPU offload there is no event stream, so no progress either.
    let loader = Loader::new(fake.router(true), ROUTER_PID, CONTEXT, None, timing);
    let harness = Harness::with_loader(fake, loader, Vec::new(), None);
    assert_eq!(
        harness.dispatch().await.unwrap_err(),
        "llama.cpp reported no progress loading local-qwen4 for 1 seconds"
    );
    assert_eq!(harness.fake.unload_requests(), 1);
    harness.fake.wait_for("unloaded").await;
}

/// GPU offload with a one-second stall timeout and a worker that reports
/// loading progress every 100 ms.
async fn progressing(reports: u32, repeat: bool, limit: Duration) -> Harness {
    let timing = LoadTiming {
        stall: Duration::from_secs(1),
        limit,
        ..timing()
    };
    let harness = Harness::gpu_with(FULL_RSS_KIB, Some(full_offload_memory()), timing).await;
    harness.fake.with(|state| {
        state.progress = Some(ProgressScript {
            interval: Duration::from_millis(100),
            reports,
            repeat,
        });
    });
    harness
}

#[tokio::test]
async fn a_load_that_keeps_progressing_outlives_the_stall_timeout() {
    let harness = progressing(u32::MAX, false, Duration::from_secs(20)).await;
    // A cold read from slow storage: three stall timeouts long.
    harness
        .fake
        .with(|state| state.load_delay = Duration::from_secs(3));
    let started = Instant::now();
    harness.dispatch().await.unwrap();
    assert!(started.elapsed() >= Duration::from_secs(3));
    assert_eq!(harness.fake.status(), "loaded");
    assert_eq!(harness.fake.load_requests(), 1);
    assert_eq!(harness.fake.unload_requests(), 0);
}

#[tokio::test]
async fn a_load_whose_progress_stops_is_unloaded_after_the_stall_timeout() {
    // Progress for 1.5 seconds, then silence while the model stays loading.
    let harness = progressing(15, false, Duration::from_secs(20)).await;
    harness.fake.with(|state| state.load = LoadScript::Stuck);
    let started = Instant::now();
    assert_eq!(
        harness.dispatch().await.unwrap_err(),
        "llama.cpp reported no progress loading local-qwen4 for 1 seconds"
    );
    // The stall is counted from the last report, not from the load request.
    assert!(started.elapsed() >= Duration::from_millis(2_500));
    assert_eq!(harness.fake.unload_requests(), 1);
    harness.fake.wait_for("unloaded").await;
}

#[tokio::test]
async fn a_repeated_progress_value_is_not_progress() {
    let harness = progressing(u32::MAX, true, Duration::from_secs(20)).await;
    harness.fake.with(|state| state.load = LoadScript::Stuck);
    let started = Instant::now();
    assert_eq!(
        harness.dispatch().await.unwrap_err(),
        "llama.cpp reported no progress loading local-qwen4 for 1 seconds"
    );
    assert!(started.elapsed() < Duration::from_millis(2_500));
    assert_eq!(harness.fake.unload_requests(), 1);
}

#[tokio::test]
async fn a_progressing_load_still_ends_at_the_limit() {
    let harness = progressing(u32::MAX, false, Duration::from_secs(2)).await;
    harness.fake.with(|state| state.load = LoadScript::Stuck);
    assert_eq!(
        harness.dispatch().await.unwrap_err(),
        "llama.cpp did not finish loading local-qwen4 within 2 seconds"
    );
    assert_eq!(harness.fake.unload_requests(), 1);
    harness.fake.wait_for("unloaded").await;
}

#[tokio::test]
async fn a_refused_load_request_is_a_named_error() {
    let harness = Harness::cpu().await;
    harness
        .fake
        .with(|state| state.load = LoadScript::Refuse("500 Internal Server Error"));
    assert_eq!(
        harness.dispatch().await.unwrap_err(),
        "llama.cpp refused to load local-qwen4 (HTTP 500)"
    );
}

#[tokio::test]
async fn a_load_that_ends_without_a_failure_is_interrupted() {
    let harness = Harness::cpu().await;
    harness.fake.with(|state| state.load = LoadScript::Stuck);
    let control = harness.fake.control();
    let fake = harness.fake.clone();
    let unload = tokio::spawn(async move {
        fake.wait_for("loading").await;
        control.unload(MODEL).await.unwrap();
    });
    assert_eq!(
        harness.dispatch().await.unwrap_err(),
        "llama.cpp stopped loading local-qwen4 before it was ready"
    );
    unload.await.unwrap();
}

#[tokio::test]
async fn an_unowned_listener_gets_no_load_request() {
    let fake = FakeRouter::start().await;
    let loader = Loader::new(fake.router(false), ROUTER_PID, CONTEXT, None, timing());
    assert_eq!(
        loader.ensure_loaded().await,
        Err(LoadError::ListenerUnavailable)
    );
    assert_eq!(fake.load_requests(), 0);
}

#[tokio::test]
async fn a_fully_offloaded_load_is_verified_once() {
    let harness = Harness::gpu(FULL_RSS_KIB, Some(full_offload_memory())).await;
    harness.dispatch().await.unwrap();
    let worker = harness.fake.model_pid().unwrap();
    harness.dispatch().await.unwrap();
    assert_eq!(harness.fake.load_requests(), 1);
    assert_eq!(harness.fake.unload_requests(), 0);
    assert!(alive(worker));
}

#[tokio::test]
async fn the_file_backed_rss_alone_can_verify_full_offload() {
    // An older router sends no memory report.
    let harness = Harness::gpu(FULL_RSS_KIB, None).await;
    harness.dispatch().await.unwrap();
    assert_eq!(harness.fake.unload_requests(), 0);
}

async fn assert_unloaded(harness: &Harness, worker: u32) {
    assert_eq!(harness.fake.unload_requests(), 1);
    assert_eq!(harness.fake.status(), "unloaded");
    tokio::time::timeout(Duration::from_secs(5), async {
        while alive(worker) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the spilled worker kept running");
}

async fn spilled(harness: &Harness) -> (String, u32) {
    let error = harness.dispatch().await.unwrap_err();
    let workers = harness.fake.with(|state| state.workers.clone());
    assert_eq!(workers.len(), 1);
    (error, workers[0])
}

#[tokio::test]
async fn a_load_with_model_file_pages_resident_is_unloaded() {
    let harness = Harness::gpu(SPILLED_RSS_KIB, Some(full_offload_memory())).await;
    let (error, worker) = spilled(&harness).await;
    assert_eq!(
        error,
        "llama.cpp loaded local-qwen4 with part of it on the CPU instead of the GPU (the worker \
         holds 16,076 MiB of the model file in memory; full offload stays under 4,090 MiB), so \
         Quip unloaded it. The weights and the 184,320-token context must fit in free GPU \
         memory; free GPU memory or lower context_tokens"
    );
    assert_unloaded(&harness, worker).await;
}

#[tokio::test]
async fn a_load_short_of_the_pinned_gpu_bytes_is_unloaded() {
    let short = 17_157_345_792 * 99 / 100 - 1;
    let harness = Harness::gpu(FULL_RSS_KIB, Some(memory(short, 12_060_602_368))).await;
    let (error, worker) = spilled(&harness).await;
    assert!(
        error.starts_with("llama.cpp loaded local-qwen4 with part of it on the CPU"),
        "{error}"
    );
    assert!(
        error.contains("full offload puts at least 16,198 MiB there"),
        "{error}"
    );
    assert_unloaded(&harness, worker).await;
}

#[tokio::test]
async fn a_missing_report_never_hides_a_spill() {
    let harness = Harness::gpu(SPILLED_RSS_KIB, None).await;
    let (error, worker) = spilled(&harness).await;
    assert!(error.contains("part of it on the CPU"), "{error}");
    assert_unloaded(&harness, worker).await;
}

#[tokio::test]
async fn an_unverifiable_load_is_unloaded() {
    let harness = Harness::gpu(FULL_RSS_KIB, Some(full_offload_memory())).await;
    // The worker's /proc entry is never written.
    harness.fake.with(|state| state.proc = None);
    let (error, worker) = spilled(&harness).await;
    assert_eq!(
        error,
        "Quip could not confirm that llama.cpp loaded local-qwen4 entirely on the GPU (the \
         worker's memory could not be read), so Quip unloaded it"
    );
    assert_unloaded(&harness, worker).await;
}

#[tokio::test]
async fn a_classified_spill_carries_its_evidence() {
    let harness = Harness::gpu(SPILLED_RSS_KIB, Some(full_offload_memory())).await;
    let error = harness.gate.loader.ensure_loaded().await.unwrap_err();
    assert!(matches!(
        error,
        LoadError::Placement {
            verdict: Verdict::Spilled(Evidence::FileResident { .. }),
            ..
        }
    ));
}

#[tokio::test]
async fn a_report_from_an_earlier_load_never_verifies_a_new_one() {
    // The first load spills; the next one reports nothing on the stream, so
    // only its own file-backed RSS can decide.
    let harness = Harness::gpu(SPILLED_RSS_KIB, Some(memory(1, 1))).await;
    assert!(harness.dispatch().await.is_err());
    harness.fake.with(|state| {
        state.memory = None;
        if let Some(proc) = &mut state.proc {
            proc.rss_file_kib = FULL_RSS_KIB;
        }
    });
    harness.dispatch().await.unwrap();
    assert_eq!(harness.fake.load_requests(), 2);
}

#[tokio::test]
async fn a_full_load_records_the_workers_vram() {
    let harness = Harness::gpu(FULL_RSS_KIB, Some(full_offload_memory())).await;
    assert_eq!(harness.recorded(), None);
    harness.dispatch().await.unwrap();
    assert_eq!(
        harness.recorded(),
        Some(FullLoad {
            worker_mib: WORKER_MIB,
            free_after_mib: FREE_AFTER_MIB,
        })
    );
}

#[tokio::test]
async fn a_full_load_beside_another_compute_job_records_nothing() {
    let harness = Harness::gpu(FULL_RSS_KIB, Some(full_offload_memory())).await;
    harness.fake.with(|state| {
        state.gpu.idle_free_mib += 600;
        state.gpu.foreign = vec![ComputeApp {
            pid: 48_213,
            name: Some("python3".into()),
            used_mib: Some(600),
        }];
    });
    harness.dispatch().await.unwrap();
    assert_eq!(harness.recorded(), None);
}

/// A loader whose records hold the 184,320-token full load.
async fn recorded_harness(memory: Option<serde_json::Value>) -> Harness {
    let records = private_temp();
    ExpectedVram::open(records.path(), PRESET.into(), CONTEXT)
        .record(FullLoad {
            worker_mib: WORKER_MIB,
            free_after_mib: FREE_AFTER_MIB,
        })
        .await;
    Harness::gpu_recorded(FULL_RSS_KIB, memory, timing(), records).await
}

#[tokio::test]
async fn a_worker_below_the_recorded_vram_is_unloaded_as_spilled() {
    // The file-backed RSS looks full and the router sent no memory report,
    // but the worker sits on a plateau below the last full load.
    for memory in [None, Some(full_offload_memory())] {
        let harness = recorded_harness(memory).await;
        harness
            .fake
            .with(|state| state.gpu.worker_mib = Some(21_300));
        let (error, worker) = spilled(&harness).await;
        assert_eq!(
            error,
            "llama.cpp loaded local-qwen4 with part of it on the CPU instead of the GPU (the \
             worker holds 21,300 MiB of GPU memory; the last full load of this context held \
             22,944 MiB, and a full load holds at least 22,256 MiB), so Quip unloaded it. The \
             weights and the 184,320-token context must fit in free GPU memory; free GPU \
             memory or lower context_tokens"
        );
        assert_unloaded(&harness, worker).await;
        // A spilled load never replaces the record.
        assert_eq!(harness.recorded().unwrap().worker_mib, WORKER_MIB);
    }
}

#[tokio::test]
async fn a_worker_within_the_recorded_vram_is_verified_and_recorded_again() {
    let harness = recorded_harness(Some(full_offload_memory())).await;
    harness
        .fake
        .with(|state| state.gpu.worker_mib = Some(WORKER_MIB - 100));
    harness.dispatch().await.unwrap();
    assert_eq!(harness.fake.unload_requests(), 0);
    assert_eq!(harness.recorded().unwrap().worker_mib, WORKER_MIB - 100);
}
