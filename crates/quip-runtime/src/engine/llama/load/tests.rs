use super::*;
use crate::capacity::plan::split::{PIPELINE_MODE, PipelineMode};
use crate::engine::llama::{
    FixedPool, LlamaGate,
    fake_router::{
        FREE_AFTER_MIB, FakeGpu, FakeProc, FakeRouter, LoadScript, MODEL, ProgressScript,
        ROUTER_PID, WORKER_MIB, alive, full_offload_memory, memory, q3_layout, split_loads,
        split_loads_in, split_memory, split_shares,
    },
    gpu::ComputeApp,
    idle,
    placement::{
        Evidence, Expectation, GpuShare, MemoryReports, SplitExpectation, SseTask, WeightPlacement,
        watch_memory_reports,
    },
};
use quip_agent::executor::InferenceGate;
use std::{
    os::unix::fs::PermissionsExt,
    sync::{Arc, Mutex as StdMutex, atomic::AtomicBool},
};
use tokio::sync::{RwLock, watch};

const EXPECTED: WeightPlacement = WeightPlacement {
    gpu_bytes: 17_157_345_792,
    host_bytes: 29_715_747_712 - 17_644_137_984,
    projector_bytes: 899_263_424,
};
const CONTEXT: u32 = 184_320;
/// The capacity planner's estimate for these weights and projector.
const ESTIMATE: VramModel = VramModel {
    weights_bytes: EXPECTED.gpu_bytes,
    projector_bytes: EXPECTED.projector_bytes,
    overhead: crate::capacity::plan::QWEN4_B13085_OVERHEAD,
};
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
        gpu_poll: Duration::from_secs(5),
        retry_interval: Duration::from_secs(300),
    }
}

/// A wait clock that moves only when the test advances it. Load polling
/// keeps real time.
struct ManualClock {
    start: Instant,
    elapsed: watch::Sender<Duration>,
    /// Every wait sleep the loader has started.
    sleeps: StdMutex<Vec<Duration>>,
}

impl ManualClock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            start: Instant::now(),
            elapsed: watch::channel(Duration::ZERO).0,
            sleeps: StdMutex::default(),
        })
    }

    fn advance(&self, by: Duration) {
        self.elapsed.send_modify(|elapsed| *elapsed += by);
    }

    fn sleeps(&self) -> Vec<Duration> {
        self.sleeps.lock().unwrap().clone()
    }

    /// Wait until the loader has started `count` wait sleeps.
    async fn slept(&self, count: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while self.sleeps.lock().unwrap().len() < count {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the dispatch never started wait {count}"));
    }

    /// Advance one poll at a time up to `total`, waiting for each poll.
    async fn poll_for(&self, total: Duration) {
        let step = timing().gpu_poll;
        for _ in 0..total.as_secs() / step.as_secs() {
            let polls = self.sleeps().len();
            self.advance(step);
            self.slept(polls + 1).await;
        }
    }
}

impl WaitClock for ManualClock {
    fn now(&self) -> Instant {
        self.start + *self.elapsed.borrow()
    }

    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.sleeps.lock().unwrap().push(duration);
        let deadline = *self.elapsed.borrow() + duration;
        let mut elapsed = self.elapsed.subscribe();
        Box::pin(async move {
            let _ = elapsed.wait_for(|elapsed| *elapsed >= deadline).await;
        })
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
    clock: Arc<ManualClock>,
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
        Self::gpu_sized(
            rss_file_kib,
            memory,
            timing,
            records,
            CONTEXT,
            Some(ESTIMATE),
        )
        .await
    }

    /// GPU offload at `context` tokens, with the planning estimate
    /// `estimate`.
    async fn gpu_sized(
        rss_file_kib: u64,
        memory: Option<serde_json::Value>,
        timing: LoadTiming,
        records: tempfile::TempDir,
        context: u32,
        estimate: Option<VramModel>,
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
            expected: ExpectedVram::open(records.path(), PRESET.into(), context, 1),
            estimate,
            split: None,
        };
        let loader = Loader::new(
            fake.router(true),
            ROUTER_PID,
            context,
            Some(offload),
            timing,
        );
        Self::with_loader(fake, loader, vec![proc, records], Some(task))
    }

    /// GPU offload of the weights split 20 and 22 layer slots across two
    /// GPUs at `context` tokens in Quip's pipeline mode, whose load reports
    /// the host copies of the graph inputs that mode keeps.
    async fn split(context: u32) -> Self {
        Self::split_with(
            context,
            PIPELINE_MODE,
            PIPELINE_MODE.copies(),
            Some(ESTIMATE),
        )
        .await
    }

    /// [`Self::split`] with pipeline parallelism on, whose load reports
    /// `copies` copies of the graph inputs on the host: four, or one where
    /// llama.cpp turned parallelism off for it.
    async fn split_on(context: u32, copies: u64) -> Self {
        Self::split_with(context, PipelineMode::On, copies, Some(ESTIMATE)).await
    }

    /// A split in pipeline mode `mode` whose load reports `copies` copies
    /// of the graph inputs, with the planning estimate `estimate`.
    async fn split_with(
        context: u32,
        mode: PipelineMode,
        copies: u64,
        estimate: Option<VramModel>,
    ) -> Self {
        Self::split_offload(context, mode, copies, estimate, true).await
    }

    /// The split launch of [`Self::split`] with `allow_partial_offload`,
    /// whose preset leaves each GPU's share to llama.cpp's fit, so only the
    /// GPUs' total is checked, and whose host keeps four copies of the
    /// graph inputs.
    async fn split_partial(context: u32) -> Self {
        let mut harness =
            Self::split_offload(context, PipelineMode::On, 1, Some(ESTIMATE), false).await;
        harness.gate.loader.keep_partial = true;
        harness
    }

    /// A split whose expectation checks each GPU's share with `full`
    /// offload and leaves it to llama.cpp's fit without.
    async fn split_offload(
        context: u32,
        mode: PipelineMode,
        copies: u64,
        estimate: Option<VramModel>,
        full: bool,
    ) -> Self {
        let counts = [20, 22];
        let fake = FakeRouter::start().await;
        let (proc, records) = (private_temp(), private_temp());
        fake.with(|state| {
            state.proc = Some(FakeProc {
                root: proc.path().to_owned(),
                rss_file_kib: FULL_RSS_KIB,
            });
            state.memory = Some(split_memory(&counts, u64::from(context), copies));
            state.more_gpus = vec![FakeGpu::at(1)];
        });
        let reports = MemoryReports::for_gpus(counts.len());
        let task = watch_memory_reports(fake.router(true), reports.clone());
        let expected = Expectation {
            weights: EXPECTED,
            split: Some(SplitExpectation {
                gpus: split_shares(&counts)
                    .into_iter()
                    .enumerate()
                    .map(|(index, bytes)| GpuShare {
                        label: format!("GPU {index} (GPU-0000000{index}…)"),
                        model_bytes: full.then_some(bytes),
                    })
                    .collect(),
                pipeline_context: (full && mode == PipelineMode::On).then_some(u64::from(context)),
                copy_bytes_per_token:
                    crate::engine::llama::placement::PIPELINE_COPY_BYTES_PER_TOKEN,
            }),
        };
        let placement = PlacementCheck::expecting(expected, reports)
            .with_proc_root(proc.path().to_owned(), Duration::from_millis(500));
        let offload = Offload {
            placement,
            gpu: fake.gpu_read(),
            expected: ExpectedVram::open(records.path(), PRESET.into(), context, counts.len()),
            estimate,
            split: Some(SplitLoad {
                fixed_slots: None,
                layout: *q3_layout(),
                devices: split_loads_in(&counts, mode),
                host_bytes: mode.host_bytes(u64::from(context)),
            }),
        };
        let loader = Loader::new(
            fake.router(true),
            ROUTER_PID,
            context,
            Some(offload),
            timing(),
        );
        Self::with_loader(fake, loader, vec![proc, records], Some(task))
    }

    fn with_loader(
        fake: FakeRouter,
        loader: Loader,
        directories: Vec<tempfile::TempDir>,
        reports: Option<SseTask>,
    ) -> Self {
        let clock = ManualClock::new();
        let gate = LlamaGate {
            hardware: None,
            slots: Default::default(),
            transition: Arc::new(RwLock::new(())),
            accepting: Arc::new(AtomicBool::new(true)),
            pid: ROUTER_PID,
            owned: Arc::new(|| true),
            activity: idle::Activity::new(),
            loader: loader.with_clock(clock.clone()),
        };
        Self {
            fake,
            gate,
            clock,
            _directories: directories,
            _reports: reports,
        }
    }

    /// Run a dispatch beside `test`, which drives the fake and the clock
    /// while the dispatch waits.
    async fn dispatch_while(&self, test: impl Future<Output = ()>) -> Result<(), String> {
        let (result, ()) = tokio::join!(self.dispatch(), test);
        result
    }

    fn waiting(&self) -> Option<String> {
        self.gate.loader.wait_status()
    }

    fn gpu_reads(&self) -> usize {
        self.fake.with(|state| state.gpu_reads)
    }

    async fn dispatch(&self) -> Result<(), String> {
        let _lease = self.gate.acquire()?;
        self.gate.check_dispatch().await
    }

    /// The last full load the loader has recorded, on each GPU.
    fn recorded(&self) -> Option<Vec<FullLoad>> {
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
    // A display holds 50 MiB, which the estimated need of 24,000 MiB still
    // admits.
    harness.fake.with(|state| {
        state.load = LoadScript::Fail(1);
        state.gpu.non_compute_mib = 50;
    });
    let error = harness.dispatch().await.unwrap_err();
    assert_eq!(
        error,
        "model name=local-qwen4 failed to load: its llama.cpp worker exited with code 1; \
         the GPU had 24,016 MiB free. The weights and the 184,320-token context must fit in \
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
    assert_eq!(
        harness.gate.model_load(),
        Some(quip_types::ModelLoad::Unloaded)
    );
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
        loader.ensure_loaded(&idle::Activity::new(), false).await,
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
    assert_eq!(
        harness.gate.model_load(),
        Some(quip_types::ModelLoad::Unloaded)
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while alive(worker) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the spilled worker kept running");
}

/// Dispatch until a spilled load has been unloaded and the dispatch waits,
/// then cancel it. Returns the wait message and the worker.
async fn spilled(harness: &Harness) -> (String, u32) {
    // Boxed, so that dropping it cancels the dispatch here.
    let mut dispatch = Box::pin(harness.dispatch());
    tokio::select! {
        result = &mut dispatch => panic!("a spilled load must wait, not end with {result:?}"),
        () = harness.clock.slept(1) => {}
    }
    let message = harness.waiting().expect("a waiting dispatch shows why");
    drop(dispatch);
    assert_eq!(harness.waiting(), None);
    let workers = harness.fake.with(|state| state.workers.clone());
    assert_eq!(workers.len(), 1);
    (message, workers[0])
}

const RETRY_NOTE: &str = "Quip loads it again at most once every 5 minutes.";

/// Dispatch a load that blocks the run, and return the error and the worker.
async fn blocked(harness: &Harness) -> (String, u32) {
    let error = harness.dispatch().await.unwrap_err();
    assert_eq!(harness.waiting(), None);
    let workers = harness.fake.with(|state| state.workers.clone());
    assert_eq!(workers.len(), 1);
    (error, workers[0])
}

#[tokio::test]
async fn a_load_with_model_file_pages_resident_is_unloaded() {
    // Nothing shows that this load ever fit, and no other compute process
    // was on the GPU, so waiting would hide that it does not fit.
    let harness = Harness::gpu(SPILLED_RSS_KIB, Some(full_offload_memory())).await;
    let (error, worker) = blocked(&harness).await;
    assert_eq!(
        error,
        "llama.cpp loaded local-qwen4 with part of it on the CPU instead of the GPU (the \
         worker holds 16,076 MiB of the model file in memory; full offload stays under 4,090 \
         MiB), so Quip unloaded it. The weights and the 184,320-token context must fit in \
         free GPU memory; free GPU memory or lower context_tokens"
    );
    assert_unloaded(&harness, worker).await;
}

#[tokio::test]
async fn a_load_short_of_the_pinned_gpu_bytes_is_unloaded() {
    let short = 17_157_345_792 * 99 / 100 - 1;
    let harness = Harness::gpu(FULL_RSS_KIB, Some(memory(short, 12_060_602_368))).await;
    let (error, worker) = blocked(&harness).await;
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
    let (error, worker) = blocked(&harness).await;
    assert!(error.contains("part of it on the CPU"), "{error}");
    assert_unloaded(&harness, worker).await;
}

#[tokio::test]
async fn an_unverifiable_load_is_unloaded_and_blocks_the_run() {
    // Even a load that fit before: no GPU change makes the worker readable.
    let harness = recorded_harness(Some(full_offload_memory())).await;
    // The worker's /proc entry is never written.
    harness.fake.with(|state| state.proc = None);
    harness.fake.with(|state| state.gpu.worker_mib = None);
    let (error, worker) = blocked(&harness).await;
    assert_eq!(
        error,
        "Quip could not confirm that llama.cpp loaded local-qwen4 entirely on the GPU (the \
         worker's memory could not be read), so Quip unloaded it"
    );
    assert_unloaded(&harness, worker).await;
    // The next dispatch loads again at once.
    harness
        .fake
        .with(|state| state.gpu.worker_mib = Some(WORKER_MIB));
    let error = harness.dispatch().await.unwrap_err();
    assert!(error.starts_with("Quip could not confirm"), "{error}");
    assert_eq!(harness.fake.load_requests(), 2);
}

#[tokio::test]
async fn a_classified_spill_carries_its_evidence() {
    let harness = Harness::gpu(SPILLED_RSS_KIB, Some(full_offload_memory())).await;
    // Another client loaded the model.
    harness.fake.load().await;
    let error = harness
        .gate
        .loader
        .check_placement(&mut LoadState::default(), None, &harness.gate.activity)
        .await
        .unwrap_err();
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
    // The first load spills and waits, since the same load fit before; the
    // retry reports nothing on the stream, so only its own file-backed RSS
    // and VRAM can decide.
    let harness = recorded_harness(Some(memory(1, 1))).await;
    rss_file(&harness, SPILLED_RSS_KIB);
    harness
        .dispatch_while(async {
            harness.clock.slept(1).await;
            harness.fake.with(|state| {
                state.memory = None;
                state.gpu.idle_free_mib += 1;
            });
            rss_file(&harness, FULL_RSS_KIB);
            harness.clock.advance(Duration::from_secs(300));
        })
        .await
        .unwrap();
    assert_eq!(harness.fake.load_requests(), 2);
    assert_eq!(harness.waiting(), None);
}

/// The file-backed RSS of the next worker, in KiB.
fn rss_file(harness: &Harness, kib: u64) {
    harness.fake.with(|state| {
        if let Some(proc) = &mut state.proc {
            proc.rss_file_kib = kib;
        }
    });
}

#[tokio::test]
async fn a_full_load_records_the_workers_vram() {
    let harness = Harness::gpu(FULL_RSS_KIB, Some(full_offload_memory())).await;
    assert_eq!(harness.recorded(), None);
    harness.dispatch().await.unwrap();
    assert_eq!(
        harness.recorded(),
        Some(vec![FullLoad {
            worker_mib: WORKER_MIB,
            free_after_mib: FREE_AFTER_MIB,
        }])
    );
}

fn python(used_mib: u64) -> Vec<ComputeApp> {
    vec![ComputeApp {
        pid: 48_213,
        name: Some("python3".into()),
        used_mib: Some(used_mib),
    }]
}

#[tokio::test]
async fn a_full_load_beside_another_compute_job_records_nothing() {
    let harness = Harness::gpu(FULL_RSS_KIB, Some(full_offload_memory())).await;
    // The other job starts while the model loads, so the loaded model waits
    // for it.
    harness
        .fake
        .with(|state| state.load_delay = Duration::from_millis(300));
    harness
        .dispatch_while(async {
            while harness.fake.load_requests() == 0 {
                sleep(Duration::from_millis(5)).await;
            }
            harness.fake.with(|state| {
                state.gpu.idle_free_mib += 600;
                state.gpu.foreign = python(600);
            });
            harness.clock.slept(1).await;
            assert_eq!(
                harness.waiting().unwrap(),
                "Another compute job is using the GPU. Process 48213 (python3) uses 600 MiB."
            );
            harness.fake.with(|state| state.gpu.foreign.clear());
            harness.clock.advance(Duration::from_secs(5));
        })
        .await
        .unwrap();
    assert_eq!(harness.recorded(), None);
    assert_eq!(harness.fake.load_requests(), 1);
    assert_eq!(harness.fake.unload_requests(), 0);
}

/// A loader whose records hold the 184,320-token full load.
async fn recorded_harness(memory: Option<serde_json::Value>) -> Harness {
    recorded_harness_with(
        memory,
        FullLoad {
            worker_mib: WORKER_MIB,
            free_after_mib: FREE_AFTER_MIB,
        },
    )
    .await
}

async fn recorded_harness_with(memory: Option<serde_json::Value>, load: FullLoad) -> Harness {
    let records = private_temp();
    ExpectedVram::open(records.path(), PRESET.into(), CONTEXT, 1)
        .record(vec![load])
        .await;
    Harness::gpu_recorded(FULL_RSS_KIB, memory, timing(), records).await
}

#[tokio::test]
async fn a_saved_gpu_exclusion_blocks_a_cold_load_before_the_watcher_ticks() {
    let harness = recorded_harness(Some(full_offload_memory())).await;
    assert!(
        harness
            .gate
            .loader
            .load_allowed
            .set(Arc::new(|| false))
            .is_ok()
    );
    let error = harness.dispatch().await.unwrap_err();
    assert!(error.contains("saved GPU limits"), "{error}");
    assert_eq!(harness.fake.load_requests(), 0);
}

#[tokio::test]
async fn an_exiting_worker_only_holds_up_a_capped_load_while_it_still_owns_memory() {
    for cancel in [false, true] {
        let mut harness = recorded_harness(Some(full_offload_memory())).await;
        harness
            .fake
            .with(|state| state.gpu.limit_mib = Some(WORKER_MIB));
        let offload = harness.gate.loader.offload.as_mut().unwrap();
        let read = offload.gpu.clone();
        let fake = harness.fake.clone();
        offload.gpu = Arc::new(move |pid| {
            let mut gpu = read(pid)?;
            if fake.with(|state| state.gpu_reads) == 1 {
                gpu.devices[0].owned.push(ComputeApp {
                    pid: 10,
                    name: None,
                    used_mib: Some(1),
                });
                gpu.devices[0].free_mib -= 1;
            }
            Ok(gpu)
        });
        let waiting = async {
            harness.clock.slept(1).await;
            assert!(harness.waiting().unwrap().contains("still holds 1 MiB"));
            assert_eq!(harness.fake.load_requests(), 0);
        };
        if cancel {
            tokio::select! {
                result = harness.dispatch() => panic!("did not wait for the old worker: {result:?}"),
                () = waiting => {}
            }
            assert_eq!(harness.fake.load_requests(), 0);
        } else {
            harness
                .dispatch_while(async {
                    waiting.await;
                    harness.clock.advance(timing().gpu_poll);
                })
                .await
                .unwrap();
            assert_eq!(harness.fake.load_requests(), 1);
        }
        assert!(harness.waiting().is_none());
        assert_eq!(harness.gate.activity.leases(), 0);
    }
}

async fn await_retirement(gate: &LlamaGate, fake: &FakeRouter) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while gate.activity.retiring() {
            sleep(Duration::from_millis(5)).await;
        }
        gate.activity.settled().await;
    })
    .await
    .expect("the rejected worker did not retire");
    assert_eq!(fake.status(), "unloaded");
    assert_eq!(fake.unload_requests(), 1);
    assert!(fake.with(|state| state.chats.is_empty()));
}

#[tokio::test]
async fn a_capped_load_one_mib_over_forecast_retires_and_raises_the_next_forecast() {
    let harness = recorded_harness(Some(full_offload_memory())).await;
    harness.fake.with(|state| {
        state.gpu.limit_mib = Some(WORKER_MIB);
        state.gpu.worker_mib = Some(WORKER_MIB + 1);
    });
    let gate = Arc::new(harness.gate);
    assert!(FixedPool::new(&gate).is_none());
    let lease = gate.acquire().unwrap();
    let error = gate.check_dispatch().await.unwrap_err();
    assert!(error.contains("limit"), "{error}");
    drop(lease);
    await_retirement(&gate, &harness.fake).await;
    let offload = gate.loader.offload.as_ref().unwrap();
    assert_eq!(
        offload.expected.last().unwrap()[0].worker_mib,
        WORKER_MIB + 1
    );
    let _lease = gate.acquire().unwrap();
    assert!(gate.check_dispatch().await.is_err());
    assert_eq!(harness.fake.load_requests(), 1);
}

#[tokio::test]
async fn capped_dispatch_checks_the_reserve_and_worker_on_the_final_reading() {
    for missing in [false, true] {
        let mut harness = recorded_harness(Some(full_offload_memory())).await;
        harness
            .fake
            .with(|state| state.gpu.limit_mib = Some(WORKER_MIB));
        let offload = harness.gate.loader.offload.as_mut().unwrap();
        let read = offload.gpu.clone();
        let fake = harness.fake.clone();
        offload.gpu = Arc::new(move |pid| {
            let mut gpu = read(pid)?;
            if fake.with(|state| state.gpu_reads) >= 3 {
                if missing {
                    // Only another process from the same router is visible.
                    gpu.devices[0].owned[0].pid = 0;
                } else {
                    gpu.devices[0].free_mib = RESERVE_MIB - 1;
                }
            }
            Ok(gpu)
        });
        let gate = Arc::new(harness.gate);
        assert!(FixedPool::new(&gate).is_none());
        let lease = gate.acquire().unwrap();
        assert!(gate.check_dispatch().await.is_err());
        drop(lease);
        await_retirement(&gate, &harness.fake).await;
        assert_eq!(harness.fake.load_requests(), 1);
    }
}

#[tokio::test]
async fn a_worker_below_the_recorded_vram_is_unloaded_as_spilled_without_the_memory_report() {
    // The file-backed RSS looks full and the router sent no memory report,
    // but the worker sits on a plateau below the last full load.
    let harness = recorded_harness(None).await;
    harness
        .fake
        .with(|state| state.gpu.worker_mib = Some(WORKER_MIB - 175));
    let (message, worker) = spilled(&harness).await;
    assert_eq!(
        message,
        format!(
            "llama.cpp loaded local-qwen4 with part of it on the CPU instead of the GPU (the \
             worker holds 22,769 MiB of GPU memory; the last full load of this context held \
             22,944 MiB, and a full load holds at least 22,816 MiB), so Quip unloaded it. The \
             weights and the 184,320-token context must fit in free GPU memory; free GPU \
             memory or lower context_tokens. {WAITING_FOR_CHANGE} {RETRY_NOTE}"
        )
    );
    assert_unloaded(&harness, worker).await;
    // A spilled load never replaces the record.
    assert_eq!(harness.recorded().unwrap()[0].worker_mib, WORKER_MIB);
}

#[tokio::test]
async fn a_stale_vram_record_is_replaced_when_both_direct_signals_say_full() {
    // A record from a larger projector, or one inflated by creep: the
    // memory report and the file-backed RSS both see a full load.
    let harness = recorded_harness_with(
        Some(full_offload_memory()),
        FullLoad {
            worker_mib: 23_730,
            free_after_mib: FREE_AFTER_MIB,
        },
    )
    .await;
    // The GPU has the memory the record asks for.
    harness
        .fake
        .with(|state| state.gpu.idle_free_mib = 23_730 + FREE_AFTER_MIB);
    harness.dispatch().await.unwrap();
    assert_eq!(harness.fake.unload_requests(), 0);
    assert_eq!(
        harness.recorded(),
        Some(vec![FullLoad {
            worker_mib: WORKER_MIB,
            free_after_mib: 23_730 + FREE_AFTER_MIB - WORKER_MIB,
        }])
    );
}

#[tokio::test]
async fn a_worker_within_the_recorded_vram_is_verified_and_recorded_again() {
    let harness = recorded_harness(Some(full_offload_memory())).await;
    harness
        .fake
        .with(|state| state.gpu.worker_mib = Some(WORKER_MIB - 100));
    harness.dispatch().await.unwrap();
    assert_eq!(harness.fake.unload_requests(), 0);
    assert_eq!(harness.recorded().unwrap()[0].worker_mib, WORKER_MIB - 100);
}

/// The recorded worker VRAM and the 1,024 MiB reserve.
const RECORDED_NEED: &str = "the 184,320-token context needs 23,968 MiB.";
const NON_COMPUTE: &str = "No compute process accounts for the memory in use: it is non-compute GPU memory use \
     (display or graphics).";

#[tokio::test]
async fn non_compute_gpu_memory_holds_the_load_until_it_is_released() {
    let harness = recorded_harness(Some(full_offload_memory())).await;
    harness.fake.with(|state| state.gpu.non_compute_mib = 2_048);
    harness
        .dispatch_while(async {
            harness.clock.slept(1).await;
            assert_eq!(
                harness.waiting().unwrap(),
                format!("GPU has 22,018 MiB free; {RECORDED_NEED} {NON_COMPUTE}")
            );
            // Real time alone never polls; each five-second poll reads the
            // GPU once and sends nothing to the router.
            let reads = harness.gpu_reads();
            sleep(Duration::from_millis(50)).await;
            assert_eq!(harness.gpu_reads(), reads);
            harness.clock.poll_for(Duration::from_secs(60)).await;
            assert_eq!(harness.gpu_reads(), reads + 12);
            assert_eq!(harness.fake.load_requests(), 0);
            harness.fake.with(|state| state.gpu.non_compute_mib = 0);
            harness.clock.advance(Duration::from_secs(5));
        })
        .await
        .unwrap();
    assert_eq!(harness.fake.load_requests(), 1);
    assert_eq!(harness.waiting(), None);
    let sleeps = harness.clock.sleeps();
    assert_eq!(sleeps.len(), 13);
    assert!(sleeps.iter().all(|sleep| *sleep == Duration::from_secs(5)));
}

#[tokio::test]
async fn another_compute_job_is_named_and_waited_out_before_loading() {
    let harness = recorded_harness(Some(full_offload_memory())).await;
    harness.fake.with(|state| state.gpu.foreign = python(2_600));
    harness
        .dispatch_while(async {
            harness.clock.slept(1).await;
            assert_eq!(
                harness.waiting().unwrap(),
                format!("GPU has 21,466 MiB free; {RECORDED_NEED} Process 48213 (python3) uses 2,600 MiB.")
            );
            // Enough free memory does not make Quip compete with it.
            harness.fake.with(|state| state.gpu.idle_free_mib += 2_600);
            harness.clock.poll_for(Duration::from_secs(5)).await;
            assert_eq!(
                harness.waiting().unwrap(),
                "Another compute job is using the GPU. Process 48213 (python3) uses 2,600 MiB."
            );
            assert_eq!(harness.fake.load_requests(), 0);
            harness.fake.with(|state| state.gpu.foreign.clear());
            harness.clock.advance(Duration::from_secs(5));
        })
        .await
        .unwrap();
    assert_eq!(harness.fake.load_requests(), 1);
}

#[tokio::test]
async fn a_loaded_model_waits_for_another_compute_job_without_unloading() {
    let harness = Harness::gpu(FULL_RSS_KIB, Some(full_offload_memory())).await;
    harness.dispatch().await.unwrap();
    harness.fake.with(|state| state.gpu.foreign = python(600));
    harness
        .dispatch_while(async {
            harness.clock.slept(1).await;
            assert_eq!(
                harness.waiting().unwrap(),
                "Another compute job is using the GPU. Process 48213 (python3) uses 600 MiB."
            );
            harness.fake.with(|state| state.gpu.foreign.clear());
            harness.clock.advance(Duration::from_secs(5));
        })
        .await
        .unwrap();
    assert_eq!(harness.fake.load_requests(), 1);
    assert_eq!(harness.fake.unload_requests(), 0);
}

/// The idle controller over the harness's gate, with a short idle period,
/// until dropped.
struct IdleRelease(tokio::task::JoinHandle<()>);

impl Drop for IdleRelease {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn idle_release(harness: &Harness) -> IdleRelease {
    IdleRelease(tokio::spawn(idle::run(
        harness.gate.activity.clone(),
        harness.gate.transition.clone(),
        harness.fake.router(true),
        Duration::from_millis(200),
    )))
}

async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !done() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what} never happened"));
}

#[tokio::test]
async fn a_loaded_model_waiting_for_another_compute_job_is_released_after_the_idle_period() {
    let harness = Harness::gpu(FULL_RSS_KIB, Some(full_offload_memory())).await;
    harness.dispatch().await.unwrap();
    let worker = harness.fake.model_pid().unwrap();
    harness.fake.with(|state| state.gpu.foreign = python(600));
    let mut controller = None;
    harness
        .dispatch_while(async {
            harness.clock.slept(1).await;
            // The waiting dispatch holds its lease, but sends the router
            // nothing until the GPU is free.
            controller = Some(idle_release(&harness));
            eventually("the idle unload", || harness.fake.unload_requests() == 1).await;
            harness.fake.wait_for("unloaded").await;
            assert!(!alive(worker));
            // The next reading waits for the free memory a load needs.
            harness.clock.poll_for(Duration::from_secs(5)).await;
            assert_eq!(
                harness.waiting().unwrap(),
                format!(
                    "GPU has 23,466 MiB free; {RECORDED_NEED} Process 48213 (python3) uses 600 MiB."
                )
            );
            harness.fake.with(|state| state.gpu.foreign.clear());
            harness.clock.advance(Duration::from_secs(5));
        })
        .await
        .unwrap();
    assert_eq!(harness.fake.load_requests(), 2);
    assert_eq!(harness.fake.unload_requests(), 1);
    assert!(alive(harness.fake.model_pid().unwrap()));
    drop(controller);
}

#[tokio::test]
async fn a_dispatch_leaving_its_gpu_wait_waits_for_an_idle_unload_in_progress() {
    let harness = Harness::gpu(FULL_RSS_KIB, Some(full_offload_memory())).await;
    harness.dispatch().await.unwrap();
    let worker = harness.fake.model_pid().unwrap();
    harness.fake.with(|state| {
        state.gpu.foreign = python(600);
        state.unload_delay = Duration::from_millis(300);
    });
    let mut controller = None;
    harness
        .dispatch_while(async {
            harness.clock.slept(1).await;
            controller = Some(idle_release(&harness));
            eventually("the idle unload", || harness.fake.unload_requests() == 1).await;
            // The other job ends while the worker is still exiting. The next
            // reading must not find the exiting worker loaded and verified.
            assert_eq!(harness.fake.status(), "loaded");
            harness.fake.with(|state| state.gpu.foreign.clear());
            harness.clock.advance(Duration::from_secs(5));
        })
        .await
        .unwrap();
    assert!(!alive(worker));
    assert_eq!(harness.fake.load_requests(), 2);
    let reloaded = harness.fake.model_pid().unwrap();
    assert_ne!(reloaded, worker);
    assert!(alive(reloaded));
    drop(controller);
}

const WAITING_FOR_CHANGE: &str =
    "Waiting for more free GPU memory or a change in the GPU's compute processes;";

#[tokio::test]
async fn a_spilled_load_that_fit_before_is_retried_after_the_gpu_changes_and_five_minutes() {
    let harness = recorded_harness(Some(full_offload_memory())).await;
    rss_file(&harness, SPILLED_RSS_KIB);
    harness
        .dispatch_while(async {
            harness.clock.slept(1).await;
            let message = harness.waiting().unwrap();
            assert!(
                message.contains("16,076 MiB of the model file"),
                "{message}"
            );
            assert!(
                message.ends_with(&format!("{WAITING_FOR_CHANGE} {RETRY_NOTE}")),
                "{message}"
            );
            // The next load would be full, but nothing on the GPU changed:
            // the same load would spill again.
            rss_file(&harness, FULL_RSS_KIB);
            harness.clock.poll_for(Duration::from_secs(600)).await;
            assert_eq!(harness.fake.load_requests(), 1);
            assert_eq!(harness.waiting().unwrap(), message);
            // A display lets go of 1 MiB.
            harness.fake.with(|state| state.gpu.idle_free_mib += 1);
            harness.clock.advance(Duration::from_secs(5));
        })
        .await
        .unwrap();
    assert_eq!(harness.fake.load_requests(), 2);
    assert_eq!(harness.fake.unload_requests(), 1);
    assert_eq!(harness.waiting(), None);
}

#[tokio::test]
async fn a_failed_load_that_fit_before_is_not_retried_until_free_memory_rises() {
    let harness = recorded_harness(Some(full_offload_memory())).await;
    harness.fake.with(|state| state.load = LoadScript::Fail(1));
    harness
        .dispatch_while(async {
            harness.clock.slept(1).await;
            let failed = harness.waiting().unwrap();
            assert!(
                failed.starts_with("model name=local-qwen4 failed to load"),
                "{failed}"
            );
            harness.fake.with(|state| state.load = LoadScript::Succeed);
            // Five and ten minutes pass with the GPU as it was.
            harness.clock.poll_for(Duration::from_secs(600)).await;
            assert_eq!(harness.fake.load_requests(), 1);
            assert_eq!(harness.waiting().unwrap(), failed);
            harness.fake.with(|state| state.gpu.idle_free_mib += 1);
            harness.clock.advance(Duration::from_secs(5));
        })
        .await
        .unwrap();
    assert_eq!(harness.fake.load_requests(), 2);
}

#[tokio::test]
async fn a_failed_load_beside_another_compute_job_waits_for_it_to_leave_even_without_a_record() {
    let harness = Harness::gpu(FULL_RSS_KIB, Some(full_offload_memory())).await;
    harness.fake.with(|state| {
        state.load = LoadScript::Fail(1);
        state.load_delay = Duration::from_millis(300);
    });
    harness
        .dispatch_while(async {
            // Another job takes the GPU while the model loads.
            eventually("the load request", || harness.fake.load_requests() == 1).await;
            harness.fake.with(|state| state.gpu.foreign = python(60));
            harness.clock.slept(1).await;
            let failed = harness.waiting().unwrap();
            assert!(
                failed.starts_with(
                    "model name=local-qwen4 failed to load: its llama.cpp worker exited with \
                     code 1; the GPU had 24,006 MiB free."
                ),
                "{failed}"
            );
            harness.clock.poll_for(Duration::from_secs(5)).await;
            assert_eq!(
                harness.waiting().unwrap(),
                "Another compute job is using the GPU. Process 48213 (python3) uses 60 MiB."
            );
            // It leaves, and a display takes the same memory: free memory
            // stays at its level after the failure, still above the
            // estimated need, but the compute processes changed. The failed
            // load waits out the rest of its interval.
            harness.fake.with(|state| {
                state.gpu.foreign.clear();
                state.gpu.non_compute_mib = 60;
                state.load = LoadScript::Succeed;
            });
            harness.clock.poll_for(Duration::from_secs(290)).await;
            assert_eq!(harness.fake.load_requests(), 1);
            assert_eq!(harness.waiting().unwrap(), failed);
            harness.clock.advance(Duration::from_secs(5));
        })
        .await
        .unwrap();
    assert_eq!(harness.fake.load_requests(), 2);
}

#[tokio::test]
async fn the_last_failed_load_holds_the_next_dispatch_to_the_same_limit_until_a_full_load() {
    let harness = recorded_harness(Some(full_offload_memory())).await;
    rss_file(&harness, SPILLED_RSS_KIB);
    let (message, _) = spilled(&harness).await;
    rss_file(&harness, FULL_RSS_KIB);
    // A cancelled and resent turn, or the next queued run, loads nothing.
    let mut dispatch = Box::pin(harness.dispatch());
    tokio::select! {
        result = &mut dispatch => panic!("the dispatch must wait, not end with {result:?}"),
        () = harness.clock.slept(2) => {}
    }
    assert_eq!(harness.waiting().unwrap(), message);
    assert_eq!(harness.fake.load_requests(), 1);
    harness.fake.with(|state| state.gpu.idle_free_mib += 1);
    harness.clock.advance(Duration::from_secs(300));
    dispatch.await.unwrap();
    assert_eq!(harness.fake.load_requests(), 2);
    // A full load clears the failure: after an unload the next dispatch
    // loads at once.
    harness.fake.control().unload(MODEL).await.unwrap();
    harness.fake.wait_for("unloaded").await;
    harness.dispatch().await.unwrap();
    assert_eq!(harness.fake.load_requests(), 3);
}

#[tokio::test]
async fn a_failed_load_that_fit_before_waits_for_memory_and_retries_after_five_minutes() {
    let harness = recorded_harness(Some(full_offload_memory())).await;
    harness.fake.with(|state| {
        state.load = LoadScript::Fail(1);
        state.load_delay = Duration::from_millis(300);
    });
    harness
        .dispatch_while(async {
            // A display takes 2 GiB while the model loads.
            while harness.fake.load_requests() == 0 {
                sleep(Duration::from_millis(5)).await;
            }
            harness.fake.with(|state| state.gpu.non_compute_mib = 2_048);
            harness.clock.slept(1).await;
            let failed = format!(
                "model name=local-qwen4 failed to load: its llama.cpp worker exited with code 1; \
                 the GPU had 22,018 MiB free. The weights and the 184,320-token context must fit \
                 in free GPU memory; free GPU memory or lower context_tokens. Waiting for more \
                 free GPU memory or a change in the GPU's compute processes; {RETRY_NOTE}"
            );
            assert_eq!(harness.waiting().unwrap(), failed);
            harness.clock.poll_for(Duration::from_secs(5)).await;
            assert_eq!(
                harness.waiting().unwrap(),
                format!("GPU has 22,018 MiB free; {RECORDED_NEED} {NON_COMPUTE}")
            );
            // The display lets go, and the next attempt still waits for the
            // retry interval.
            harness.fake.with(|state| {
                state.gpu.non_compute_mib = 0;
                state.load = LoadScript::Succeed;
            });
            harness.clock.poll_for(Duration::from_secs(290)).await;
            assert_eq!(harness.fake.load_requests(), 1);
            assert_eq!(harness.waiting().unwrap(), failed);
            harness.clock.advance(Duration::from_secs(5));
        })
        .await
        .unwrap();
    assert_eq!(harness.fake.load_requests(), 2);
}

#[tokio::test]
async fn cancelling_a_waiting_dispatch_clears_its_status_and_loads_nothing() {
    let harness = recorded_harness(Some(full_offload_memory())).await;
    harness.fake.with(|state| state.gpu.non_compute_mib = 2_048);
    // Boxed, so that dropping it cancels the dispatch here.
    let mut dispatch = Box::pin(harness.dispatch());
    tokio::select! {
        result = &mut dispatch => panic!("the dispatch must wait, not end with {result:?}"),
        () = harness.clock.slept(1) => {}
    }
    assert!(harness.waiting().is_some());
    drop(dispatch);
    assert_eq!(harness.waiting(), None);
    assert_eq!(harness.fake.load_requests(), 0);
    // Nothing is left holding the loader.
    harness.fake.with(|state| state.gpu.non_compute_mib = 0);
    harness.dispatch().await.unwrap();
    assert_eq!(harness.fake.load_requests(), 1);
}

/// A loader at `context` tokens without a recorded full load.
async fn unrecorded(context: u32, estimate: Option<VramModel>) -> Harness {
    Harness::gpu_sized(
        FULL_RSS_KIB,
        Some(full_offload_memory()),
        timing(),
        private_temp(),
        context,
        estimate,
    )
    .await
}

#[tokio::test]
async fn without_a_recorded_load_the_planning_estimate_sizes_the_need() {
    // The planner's requirement at the minimum context and at the measured
    // ceiling: the estimate of the worker plus the 1,024 MiB reserve and the
    // 32 MiB creep allowance.
    for (context, mib) in [(32_768, 20_081), (184_320, 24_000)] {
        let expected = required_free_bytes(&ESTIMATE, u64::from(context)).div_ceil(MIB);
        assert_eq!(expected, mib);
        let harness = unrecorded(context, Some(ESTIMATE)).await;
        assert_eq!(
            harness.gate.loader.need(),
            Some(LoadNeed {
                context_tokens: context,
                mib: vec![mib],
                source: NeedSource::Estimated,
            })
        );
    }

    let harness = unrecorded(CONTEXT, Some(ESTIMATE)).await;
    harness
        .fake
        .with(|state| state.gpu.non_compute_mib = WORKER_MIB + FREE_AFTER_MIB - (24_000 - 1));
    harness
        .dispatch_while(async {
            harness.clock.slept(1).await;
            assert_eq!(
                harness.waiting().unwrap(),
                "GPU has 23,999 MiB free; the 184,320-token context needs an estimated 24,000 \
                 MiB. No compute process uses the GPU. Unless a display or other non-compute \
                 use releases memory, the context does not fit this GPU; lower context_tokens."
            );
            assert_eq!(harness.fake.load_requests(), 0);
            harness.fake.with(|state| state.gpu.non_compute_mib -= 1);
            harness.clock.advance(Duration::from_secs(5));
        })
        .await
        .unwrap();
    assert_eq!(harness.fake.load_requests(), 1);
    // The full load is recorded and becomes the need.
    assert_eq!(
        harness.gate.loader.need().map(|need| need.source),
        Some(NeedSource::Measured)
    );
}

#[tokio::test]
async fn a_capped_measurement_needing_more_than_total_vram_cannot_wait_forever() {
    let harness = recorded_harness_with(
        Some(full_offload_memory()),
        FullLoad {
            worker_mib: 23_900,
            free_after_mib: 600,
        },
    )
    .await;
    harness.fake.with(|state| {
        state.gpu.idle_free_mib = 24_564;
        state.gpu.total_mib = Some(24_564);
        state.gpu.limit_mib = Some(24_318);
    });
    tokio::select! {
        result = harness.dispatch() => {
            let message = result.unwrap_err();
            assert!(message.contains("24,924 MiB") && message.contains("24,564 MiB in total"), "{message}");
        }
        () = harness.clock.slept(1) => panic!("waiting for impossible GPU capacity"),
    }
    assert_eq!(harness.fake.load_requests(), 0);
    assert_eq!(harness.waiting(), None);
}

#[tokio::test]
async fn an_estimate_above_the_gpus_total_memory_blocks_the_run_without_a_load() {
    // A smaller GPU, idle.
    let harness = unrecorded(CONTEXT, Some(ESTIMATE)).await;
    harness.fake.with(|state| {
        state.gpu.total_mib = Some(23_999);
        state.gpu.idle_free_mib = 23_500;
    });
    assert_eq!(
        harness.dispatch().await.unwrap_err(),
        "the 184,320-token context needs an estimated 24,000 MiB of free GPU memory, more than \
         the GPU's 23,999 MiB in total; lower context_tokens"
    );
    assert_eq!(harness.fake.load_requests(), 0);
    assert_eq!(harness.waiting(), None);
}

#[tokio::test]
async fn without_a_record_or_an_estimate_the_weights_projector_and_overhead_must_fit() {
    // 17,221 MiB of weights and projector, 512 MiB of overhead and the
    // 1,024 MiB reserve.
    let need = 17_221 + 512 + 1_024;
    let harness = unrecorded(CONTEXT, None).await;
    harness
        .fake
        .with(|state| state.gpu.non_compute_mib = WORKER_MIB + FREE_AFTER_MIB - (need - 1));
    harness
        .dispatch_while(async {
            harness.clock.slept(1).await;
            assert_eq!(
                harness.waiting().unwrap(),
                format!(
                    "GPU has 18,756 MiB free; the weights and projector need at least 18,757 \
                     MiB before the 184,320-token context. {NON_COMPUTE}"
                )
            );
            harness.fake.with(|state| state.gpu.non_compute_mib -= 1);
            harness.clock.advance(Duration::from_secs(5));
        })
        .await
        .unwrap();
    assert_eq!(harness.fake.load_requests(), 1);
}

#[tokio::test]
async fn a_skipped_budget_keeps_the_full_reserve_even_after_a_tight_singleton_load() {
    let harness = recorded_harness_with(
        Some(full_offload_memory()),
        FullLoad {
            worker_mib: WORKER_MIB,
            free_after_mib: 900,
        },
    )
    .await;
    harness.fake.with(|state| {
        state.gpu.limit_mib = Some(24_564);
        state.gpu.non_compute_mib = FREE_AFTER_MIB - (RESERVE_MIB - 1);
    });
    harness
        .dispatch_while(async {
            harness.clock.slept(1).await;
            assert_eq!(harness.fake.load_requests(), 0);
            harness.fake.with(|state| state.gpu.non_compute_mib -= 1);
            harness.clock.advance(Duration::from_secs(5));
        })
        .await
        .unwrap();
    assert_eq!(harness.fake.load_requests(), 1);
}

#[tokio::test]
async fn a_recorded_load_needs_its_worker_vram_and_at_most_the_reserve_it_left() {
    // That load left only 900 MiB free, so waiting for the full reserve
    // could wait for a GPU the same load already fit.
    let harness = recorded_harness_with(
        Some(full_offload_memory()),
        FullLoad {
            worker_mib: WORKER_MIB,
            free_after_mib: 900,
        },
    )
    .await;
    harness
        .fake
        .with(|state| state.gpu.non_compute_mib = WORKER_MIB + FREE_AFTER_MIB - 23_843);
    harness
        .dispatch_while(async {
            harness.clock.slept(1).await;
            assert_eq!(
                harness.waiting().unwrap(),
                format!(
                    "GPU has 23,843 MiB free; the 184,320-token context needs 23,844 MiB. \
                     {NON_COMPUTE}"
                )
            );
            harness.fake.with(|state| state.gpu.non_compute_mib -= 1);
            harness.clock.advance(Duration::from_secs(5));
        })
        .await
        .unwrap();
    assert_eq!(harness.fake.load_requests(), 1);
}

#[tokio::test]
async fn a_waiting_dispatch_waits_out_an_unreadable_gpu_for_a_minute() {
    let harness = recorded_harness(Some(full_offload_memory())).await;
    harness.fake.with(|state| state.gpu.non_compute_mib = 2_048);
    let result = harness
        .dispatch_while(async {
            harness.clock.slept(1).await;
            // nvidia-smi stalls once on a busy GPU.
            harness.fake.with(|state| state.gpu.unreadable = true);
            harness.clock.poll_for(Duration::from_secs(5)).await;
            assert_eq!(
                harness.waiting().unwrap(),
                "Quip could not read the GPU's memory and compute processes. It tries again in \
                 5 seconds, and blocks the run after 11 more failed readings in a row."
            );
            // A good reading starts the count again.
            harness.fake.with(|state| state.gpu.unreadable = false);
            harness.clock.poll_for(Duration::from_secs(5)).await;
            let message = harness.waiting().unwrap();
            assert!(message.starts_with("GPU has 22,018 MiB free"), "{message}");
            harness.fake.with(|state| state.gpu.unreadable = true);
            harness.clock.poll_for(Duration::from_secs(55)).await;
            let message = harness.waiting().unwrap();
            assert!(
                message.ends_with("after 1 more failed readings in a row."),
                "{message}"
            );
            harness.clock.advance(Duration::from_secs(5));
        })
        .await;
    // The twelfth failed reading in a row blocks the run.
    assert_eq!(result.unwrap_err(), "could not verify NVIDIA GPU admission");
    assert_eq!(harness.fake.load_requests(), 0);
}

#[tokio::test]
async fn a_waiting_dispatch_waits_out_a_dip_in_available_system_memory() {
    let harness = recorded_harness(Some(full_offload_memory())).await;
    harness.fake.with(|state| state.gpu.foreign = python(2_600));
    harness
        .dispatch_while(async {
            harness.clock.slept(1).await;
            // The other job's host memory pushes available memory below
            // 16 GiB for a while.
            harness
                .fake
                .with(|state| state.gpu.available_ram_kib = 16 * 1024 * 1024 - 104_858);
            harness.clock.poll_for(Duration::from_secs(60)).await;
            assert_eq!(
                harness.waiting().unwrap(),
                "llama.cpp needs 16 GiB of available system memory; 15.8 GiB is available. \
                 Waiting for system memory."
            );
            harness.fake.with(|state| {
                state.gpu.available_ram_kib = 64 * 1024 * 1024;
                state.gpu.foreign.clear();
            });
            harness.clock.advance(Duration::from_secs(5));
        })
        .await
        .unwrap();
    assert_eq!(harness.fake.load_requests(), 1);
}

#[tokio::test]
async fn low_system_memory_or_an_unreadable_gpu_blocks_the_dispatch() {
    let harness = Harness::gpu(FULL_RSS_KIB, Some(full_offload_memory())).await;
    harness
        .fake
        .with(|state| state.gpu.available_ram_kib = 8 * 1024 * 1024);
    assert_eq!(
        harness.dispatch().await.unwrap_err(),
        "llama.cpp needs 16 GiB of available system memory"
    );
    harness.fake.with(|state| {
        state.gpu.available_ram_kib = 64 * 1024 * 1024;
        state.gpu.unreadable = true;
    });
    assert_eq!(
        harness.dispatch().await.unwrap_err(),
        "could not verify NVIDIA GPU admission"
    );
    assert_eq!(harness.fake.load_requests(), 0);
    assert_eq!(harness.waiting(), None);
}

/// A capacity health monitor for a generation launched without a receipt.
fn health() -> Arc<HealthMonitor> {
    measured_health(None)
}

/// A capacity health monitor for a generation launched with a receipt
/// measured at `measured` tokens with the model entirely on the GPU.
fn measured_health(measured: Option<u64>) -> Arc<HealthMonitor> {
    let health = Arc::new(HealthMonitor::in_memory());
    health.launched(
        &crate::capacity::AppliedCapacity {
            schema_version: crate::capacity::CAPACITY_RECORD_SCHEMA_VERSION,
            applied_at_ms: 1_796_774_400_000,
            backend: "llama.cpp".into(),
            model: MODEL.into(),
            receipt_digest: measured.map(|_| format!("sha256:{}", "a".repeat(64))),
            worker: None,
            context_tokens: u64::from(CONTEXT),
            instances: 1,
            automatic: false,
            reason: "fixture".into(),
            gpus: Vec::new(),
            models: Vec::new(),
        },
        measured,
    );
    health
}

/// Every load that is not entirely on the GPU is reported to the engine's
/// health, and the third within a day with no other compute job on the GPU
/// marks the receipt suspect, so status suggests a re-probe.
#[tokio::test]
async fn three_spilled_loads_without_another_job_mark_the_receipt_suspect() {
    let mut harness = Harness::gpu(SPILLED_RSS_KIB, Some(full_offload_memory())).await;
    let monitor = health();
    harness.gate.loader.health = Some(monitor.clone());
    for load in 1..=3 {
        let error = harness.dispatch().await.unwrap_err();
        assert!(error.contains("part of it on the CPU"), "{error}");
        assert_eq!(harness.fake.unload_requests(), load);
        let suspect = monitor.status().and_then(|health| health.suspect);
        assert_eq!(suspect.is_some(), load == 3, "{suspect:?}");
    }
    let suspect = monitor.status().unwrap().suspect.unwrap();
    assert!(
        suspect.contains("Run /probe to measure it again."),
        "{suspect}"
    );
}

/// With `allow_partial_offload` and a context pinned above the receipt's
/// full-offload measurement, every load after an idle unload spills as
/// expected. Each shows the kept notice, and none marks the receipt suspect.
/// At or below the measurement, kept spills count as any others do.
#[tokio::test]
async fn kept_spills_above_the_measurement_never_mark_the_receipt_suspect() {
    for (measured, suspect) in [(131_072, false), (u64::from(CONTEXT), true)] {
        let mut harness = Harness::gpu(SPILLED_RSS_KIB, Some(full_offload_memory())).await;
        let monitor = measured_health(Some(measured));
        harness.gate.loader.health = Some(monitor.clone());
        harness.gate.loader.keep_partial = true;
        for load in 1..=3 {
            harness.dispatch().await.unwrap();
            // A second dispatch on the kept worker reports nothing new.
            harness.dispatch().await.unwrap();
            assert_eq!(harness.fake.load_requests(), load);
            let status = monitor.status().unwrap();
            assert!(status.degraded.is_some(), "{status:?}");
            assert_eq!(
                status.suspect.is_some(),
                suspect && load == 3,
                "measured {measured}, load {load}: {status:?}"
            );
            harness.fake.control().unload(MODEL).await.unwrap();
            harness.fake.wait_for("unloaded").await;
        }
        assert_eq!(monitor.record().unwrap().loads.len(), 3);
    }
}

/// A kept load whose worker cannot be found is reported once: later
/// dispatches know it by the router reporting no load since, and a new load
/// is checked again.
#[tokio::test]
async fn a_kept_load_without_a_worker_is_reported_once() {
    let mut harness = Harness::gpu(FULL_RSS_KIB, Some(full_offload_memory())).await;
    // The worker's /proc entry is never written.
    harness.fake.with(|state| state.proc = None);
    let monitor = health();
    harness.gate.loader.health = Some(monitor.clone());
    harness.gate.loader.keep_partial = true;
    for _ in 0..3 {
        harness.dispatch().await.unwrap();
    }
    assert_eq!(harness.fake.load_requests(), 1);
    let record = monitor.record().unwrap();
    let [load] = record.loads.as_slice() else {
        panic!("one degraded load: {record:?}");
    };
    assert_eq!(load.verdict, crate::capacity::PlacementVerdict::Unknown);
    assert!(load.kept);
    assert!(
        monitor
            .status()
            .unwrap()
            .degraded
            .unwrap()
            .starts_with("Quip could not confirm that llama.cpp loaded local-qwen4 entirely")
    );

    // After an idle unload the next load is checked and reported again.
    harness.fake.control().unload(MODEL).await.unwrap();
    harness.fake.wait_for("unloaded").await;
    harness.dispatch().await.unwrap();
    harness.dispatch().await.unwrap();
    assert_eq!(harness.fake.load_requests(), 2);
    assert_eq!(monitor.record().unwrap().loads.len(), 2);
}

/// `allow_partial_offload` keeps a spilled load, which then serves the
/// next dispatches with a persistent notice, until a load lands on the GPU.
/// Without it the same load is unloaded and the dispatch waits.
#[tokio::test]
async fn allow_partial_offload_keeps_a_spilled_load_with_a_notice() {
    let mut harness = Harness::gpu(SPILLED_RSS_KIB, Some(full_offload_memory())).await;
    let monitor = health();
    harness.gate.loader.health = Some(monitor.clone());
    harness.gate.loader.keep_partial = true;
    harness.dispatch().await.unwrap();
    harness.dispatch().await.unwrap();
    assert_eq!(harness.fake.status(), "loaded");
    assert_eq!(harness.fake.load_requests(), 1);
    assert_eq!(harness.fake.unload_requests(), 0);
    assert_eq!(harness.waiting(), None);
    let status = monitor.status().unwrap();
    let notice = status.degraded.unwrap();
    assert!(
        notice.starts_with(
            "llama.cpp loaded local-qwen4 with part of it on the CPU (the worker holds 16,076 \
             MiB of the model file in memory"
        ),
        "{notice}"
    );
    assert!(
        notice.ends_with(
            "allow_partial_offload keeps the load, so replies at the 184,320-token context may \
             be slower; the next load after an idle unload tries the GPU again."
        ),
        "{notice}"
    );
    assert_eq!(status.suspect, None);

    // The idle release unloads it, and the next load lands on the GPU.
    harness.fake.control().unload(MODEL).await.unwrap();
    harness.fake.wait_for("unloaded").await;
    rss_file(&harness, FULL_RSS_KIB);
    harness.dispatch().await.unwrap();
    assert_eq!(harness.fake.load_requests(), 2);
    assert_eq!(monitor.status(), None);

    // Without the setting, a spilled load that fit before is unloaded and
    // the dispatch waits for the GPU.
    let mut harness = recorded_harness(Some(full_offload_memory())).await;
    let monitor = health();
    harness.gate.loader.health = Some(monitor.clone());
    rss_file(&harness, SPILLED_RSS_KIB);
    let (message, worker) = spilled(&harness).await;
    assert!(message.contains("so Quip unloaded it"), "{message}");
    assert_unloaded(&harness, worker).await;
    assert_eq!(monitor.status(), None);
}

#[tokio::test]
async fn full_window_checks_host_memory_before_loading_and_gpu_reserve_afterwards() {
    let mut harness = Harness::gpu_sized(
        SPILLED_RSS_KIB,
        Some(full_offload_memory()),
        timing(),
        private_temp(),
        quip_types::FULL_CONTEXT_TOKENS as u32,
        Some(ESTIMATE),
    )
    .await;
    harness.gate.loader.keep_partial = true;
    let cgroups = private_temp();
    let proc = cgroups.path().join(format!("proc/{ROUTER_PID}"));
    std::fs::create_dir_all(&proc).unwrap();
    std::fs::write(proc.join("cgroup"), "0::/router\n").unwrap();
    let group = cgroups.path().join("sys/fs/cgroup/router");
    std::fs::create_dir_all(&group).unwrap();
    let required = 55 * 1024 * MIB;
    std::fs::write(group.join("memory.max"), (required + 1).to_string()).unwrap();
    std::fs::write(group.join("memory.high"), "max").unwrap();
    harness.gate.loader.host_floor = Some((required, LinuxRoot::at(cgroups.path())));
    harness
        .fake
        .with(|state| state.gpu.available_ram_kib = 54 * 1024 * 1024);
    let error = harness.dispatch().await.unwrap_err();
    assert!(error.contains("available host memory"), "{error}");
    assert_eq!(harness.fake.load_requests(), 0);
    harness.fake.with(|state| {
        state.gpu.available_ram_kib = 56 * 1024 * 1024;
        state.gpu.idle_free_mib = WORKER_MIB + RESERVE_MIB - 1;
    });
    // Unreadable usage and then a one-byte shortfall both stop the load.
    let error = harness.dispatch().await.unwrap_err();
    assert!(error.contains("cgroup"), "{error}");
    assert_eq!(harness.fake.load_requests(), 0);
    std::fs::write(group.join("memory.current"), "2").unwrap();
    let error = harness.dispatch().await.unwrap_err();
    assert!(
        error.contains("cgroup") && error.contains("8 GiB reserve"),
        "{error}"
    );
    assert_eq!(harness.fake.load_requests(), 0);
    // On the next admission exactly enough room permits the worker to start.
    std::fs::write(group.join("memory.current"), "1").unwrap();
    let error = harness.dispatch().await.unwrap_err();
    assert!(error.contains("1024 MiB free on the GPU"), "{error}");
    assert_eq!(harness.fake.load_requests(), 1);
    harness.fake.with(|state| state.gpu.idle_free_mib += 1);
    let expected = quip_types::FULL_CONTEXT_TOKENS;
    let properties = |slots: u32, window: u64| {
        serde_json::json!({
            "total_slots": slots,
            "default_generation_settings": {"n_ctx": window}
        })
    };
    for invalid in [
        serde_json::Value::Null,
        properties(1, expected - 1),
        properties(2, expected),
    ] {
        harness.fake.with(|state| state.properties = invalid);
        let error = harness.dispatch().await.unwrap_err();
        assert!(error.contains("1,048,576-token slot"), "{error}");
    }
    harness
        .fake
        .with(|state| state.properties = properties(1, expected));
    harness.dispatch().await.unwrap();
    harness
        .fake
        .with(|state| state.properties = properties(1, 8192));
    assert!(harness.dispatch().await.is_err());
    assert_eq!(harness.fake.load_requests(), 1);
}

/// With pipeline parallelism on, a split load that fit only after
/// llama.cpp turned it off, as at the receipt's context once free memory
/// shrank below what it measured, has the model entirely on the GPUs, so
/// it is kept with a notice but writes no VRAM records. A later load that
/// keeps parallelism ends the notice and records each GPU. Off, as Quip
/// splits, there is nothing to turn off.
#[tokio::test]
async fn a_split_load_without_pipeline_parallelism_is_kept_with_a_notice() {
    let context = 765_952;
    let mut harness = Harness::split_on(context, 1).await;
    let monitor = health();
    harness.gate.loader.health = Some(monitor.clone());
    harness.dispatch().await.unwrap();
    harness.dispatch().await.unwrap();
    assert_eq!(harness.fake.load_requests(), 1);
    assert_eq!(harness.fake.unload_requests(), 0);
    let status = monitor.status().unwrap();
    assert_eq!(
        status.pipeline_off.as_deref(),
        Some(
            "llama.cpp turned pipeline parallelism off for this load because its compute \
             buffers did not fit with it on, so prompts prefill more slowly. A capacity probe \
             finds a context that fits with it on."
        )
    );
    assert_eq!(status.degraded, None);
    assert!(monitor.record().unwrap().loads.is_empty());
    assert_eq!(harness.recorded(), None);

    // After an idle unload, a load that keeps parallelism clears it.
    harness.fake.control().unload(MODEL).await.unwrap();
    harness.fake.wait_for("unloaded").await;
    harness.fake.with(|state| {
        state.memory = Some(split_memory(&[20, 22], u64::from(context), 4));
    });
    harness.dispatch().await.unwrap();
    assert_eq!(harness.fake.load_requests(), 2);
    assert_eq!(monitor.status(), None);
    let full = FullLoad {
        worker_mib: WORKER_MIB,
        free_after_mib: FREE_AFTER_MIB,
    };
    assert_eq!(harness.recorded(), Some(vec![full; 2]));
}

/// With `allow_partial_offload`, a split load whose fit moved tensors off
/// the GPUs is kept with a notice that names the GPUs, as the two-GPU
/// qualification's partial-offload load at 1,048,576 tokens did: every
/// layer slot stayed on the GPUs, 3.27 GiB of tensors moved to the host,
/// and only the report's rows show it.
#[tokio::test]
async fn a_partial_offload_split_that_moved_tensors_to_the_host_is_kept_naming_the_gpus() {
    let context = 1_048_576;
    let fit = || {
        let mut memory = split_memory(&[20, 22], u64::from(context), 1);
        memory["devices"][0]["model"] = 8_128_079_360_u64.into();
        memory["devices"][1]["model"] = 5_519_647_744_u64.into();
        memory["devices"][2]["model"] = 15_570_251_776_u64.into();
        memory
    };
    let mut harness = Harness::split_partial(context).await;
    let monitor = health();
    harness.gate.loader.health = Some(monitor.clone());
    harness.fake.with(|state| {
        state.memory = Some(fit());
        state.properties = serde_json::json!({
            "total_slots": 1,
            "default_generation_settings": {"n_ctx": context}
        });
    });
    harness.dispatch().await.unwrap();
    harness.dispatch().await.unwrap();
    assert_eq!(harness.fake.load_requests(), 1);
    assert_eq!(harness.fake.unload_requests(), 0);
    assert_eq!(
        monitor.status().unwrap().degraded.as_deref(),
        Some(
            "llama.cpp loaded local-qwen4 with part of it on the CPU (the router reports 13,015 \
             MiB of weights on the GPUs; full offload puts at least 16,198 MiB there). \
             allow_partial_offload keeps the load, so replies at the 1,048,576-token context may \
             be slower; the next load after an idle unload tries the GPUs again."
        )
    );
    // A partial-offload load writes no VRAM record.
    assert_eq!(harness.recorded(), None);
}

/// A full-offload split load that no signal can confirm is unloaded, and
/// the message names the GPUs.
#[tokio::test]
async fn an_unconfirmed_split_load_is_unloaded_naming_the_gpus() {
    let harness = Harness::split(262_144).await;
    harness.fake.with(|state| {
        state.memory = None;
        state.proc = None;
    });
    let (error, worker) = blocked(&harness).await;
    assert_eq!(
        error,
        "Quip could not confirm that llama.cpp loaded local-qwen4 entirely on the GPUs (the \
         router sent no memory report and the worker's memory could not be read), so Quip \
         unloaded it"
    );
    assert_unloaded(&harness, worker).await;
}

/// A split load with one GPU short of its share is spilled, and the
/// message names that GPU.
#[tokio::test]
async fn a_split_load_short_on_one_gpu_names_it() {
    let context = 262_144;
    let harness = Harness::split(context).await;
    let mut memory = split_memory(&[20, 22], u64::from(context), PIPELINE_MODE.copies());
    let shares = split_shares(&[20, 22]);
    let moved = shares[1] - 6_912 * 1024 * 1024;
    memory["devices"][1]["model"] = (shares[1] - moved).into();
    memory["devices"][2]["model"] = (12_060_602_368 + moved).into();
    harness.fake.with(|state| state.memory = Some(memory));
    let (error, worker) = blocked(&harness).await;
    assert_eq!(
        error,
        "llama.cpp put part of local-qwen4 on the CPU: GPU 1 (GPU-00000001…) holds 6,912 of its \
         8,241 MiB share, so Quip unloaded it. The weights and the 262,144-token context must fit \
         in free GPU memory; free GPU memory or lower context_tokens"
    );
    assert_unloaded(&harness, worker).await;
}

/// A context whose split, 20 and 22 layer slots, fits both idle GPUs: the
/// most two idle RTX 4090s hold.
const SPLIT_CONTEXT: u32 = 933_888;
const WITHOUT_GPU_1: &str = "To run without GPU 1, uncheck it in /settings → GPUs. This turn then continues on the remaining GPUs.";

#[tokio::test]
async fn a_compute_job_on_one_gpu_of_a_split_holds_the_load_and_is_named_there() {
    let harness = Harness::split(SPLIT_CONTEXT).await;
    // Each GPU's `P_g(C)`, plus the 1,024 MiB reserve and the 32 MiB creep
    // allowance; both fit the 24,066 MiB an idle GPU has free.
    assert_eq!(
        harness.gate.loader.need(),
        Some(LoadNeed {
            context_tokens: SPLIT_CONTEXT,
            mib: vec![24_020, 23_018],
            source: NeedSource::Estimated,
        })
    );
    harness
        .fake
        .with(|state| state.more_gpus[0].foreign = python(600));
    harness
        .dispatch_while(async {
            harness.clock.slept(1).await;
            // Enough free memory does not make Quip compete with it.
            assert_eq!(
                harness.waiting().unwrap(),
                format!(
                    "Another compute job is using GPU 1 (GPU-00000001…). Process 48213 \
                     (python3) uses 600 MiB on GPU 1. {WITHOUT_GPU_1}"
                )
            );
            harness
                .fake
                .with(|state| state.more_gpus[0].foreign = python(2_600));
            harness.clock.poll_for(Duration::from_secs(5)).await;
            assert_eq!(
                harness.waiting().unwrap(),
                format!(
                    "GPU 1 (GPU-00000001…) has 21,466 MiB free; its share of the \
                     933,888-token context needs an estimated 23,018 MiB. Process 48213 \
                     (python3) uses 2,600 MiB on GPU 1. {WITHOUT_GPU_1}"
                )
            );
            assert_eq!(harness.fake.load_requests(), 0);
            harness
                .fake
                .with(|state| state.more_gpus[0].foreign.clear());
            harness.clock.advance(Duration::from_secs(5));
        })
        .await
        .unwrap();
    assert_eq!(harness.fake.load_requests(), 1);
    assert_eq!(harness.waiting(), None);
}

#[tokio::test]
async fn a_split_waits_for_each_gpus_share_and_names_a_way_around_only_while_a_gpu_is_left() {
    const GPU_0_SHORT: &str = "GPU 0 (GPU-00000000…) has 23,966 MiB free; its share of the \
                               933,888-token context needs an estimated 24,020 MiB. No compute \
                               process uses GPU 0. Unless a display or other non-compute use \
                               releases memory, its share of the context does not fit GPU 0; \
                               lower context_tokens.";
    let harness = Harness::split(SPLIT_CONTEXT).await;
    // A display holds 100 MiB of GPU 0.
    harness.fake.with(|state| state.gpu.non_compute_mib = 100);
    harness
        .dispatch_while(async {
            harness.clock.slept(1).await;
            assert_eq!(
                harness.waiting().unwrap(),
                format!(
                    "{GPU_0_SHORT} To run without GPU 0, uncheck it in /settings → GPUs. This turn then continues on the remaining GPUs."
                )
            );
            // With GPU 1 held too, no GPU is left to run on.
            harness
                .fake
                .with(|state| state.more_gpus[0].foreign = python(600));
            harness.clock.poll_for(Duration::from_secs(5)).await;
            assert_eq!(
                harness.waiting().unwrap(),
                format!(
                    "{GPU_0_SHORT} Another compute job is using GPU 1 (GPU-00000001…). Process \
                     48213 (python3) uses 600 MiB on GPU 1."
                )
            );
            harness.fake.with(|state| {
                state.gpu.non_compute_mib = 0;
                state.more_gpus[0].foreign.clear();
            });
            harness.clock.advance(Duration::from_secs(5));
        })
        .await
        .unwrap();
    assert_eq!(harness.fake.load_requests(), 1);
}

#[tokio::test]
async fn a_resident_full_window_checks_the_worker_even_without_partial_offload() {
    let expected = quip_types::FULL_CONTEXT_TOKENS;
    let harness = Harness::gpu_sized(
        FULL_RSS_KIB,
        Some(full_offload_memory()),
        timing(),
        private_temp(),
        expected as u32,
        Some(ESTIMATE),
    )
    .await;
    assert!(harness.gate.loader.host_floor.is_none());
    harness.fake.with(|state| {
        state.gpu.total_mib = Some(64 * 1024);
        state.gpu.idle_free_mib = 63 * 1024;
    });
    assert!(!harness.gate.loader.keep_partial);
    let error = harness.dispatch().await.unwrap_err();
    assert!(error.contains("1,048,576-token slot"), "{error}");
    harness.fake.with(|state| {
        state.properties = serde_json::json!({
            "total_slots": 1,
            "default_generation_settings": {"n_ctx": expected}
        });
    });
    harness.dispatch().await.unwrap();
    assert_eq!(harness.fake.load_requests(), 1);
}

#[tokio::test]
async fn an_estimate_above_one_gpus_total_memory_blocks_the_split_without_a_load() {
    let harness = Harness::split(SPLIT_CONTEXT).await;
    // A smaller GPU 1, idle.
    harness.fake.with(|state| {
        state.more_gpus[0].total_mib = Some(23_012);
        state.more_gpus[0].idle_free_mib = 22_514;
    });
    assert_eq!(
        harness.dispatch().await.unwrap_err(),
        "the 933,888-token context needs an estimated 23,018 MiB of free memory on GPU 1 \
         (GPU-00000001…), more than its 23,012 MiB in total; lower context_tokens or check more \
         GPUs"
    );
    assert_eq!(harness.fake.load_requests(), 0);
    assert_eq!(harness.waiting(), None);
}

#[tokio::test]
async fn without_an_estimate_each_gpu_of_a_split_must_fit_its_share_of_the_weights() {
    // Each GPU's blocks, the projector on GPU 0 and the output layer on the
    // last GPU, with the 512 MiB overhead and the 1,024 MiB reserve of one
    // GPU's lower bound.
    let loads = split_loads(&[20, 22]);
    let need = vec![
        (loads[0].block_bytes + EXPECTED.projector_bytes).div_ceil(MIB) + 512 + 1_024,
        (loads[1].block_bytes + q3_layout().output_bytes).div_ceil(MIB) + 512 + 1_024,
    ];
    assert_eq!(need, [10_516, 9_777]);
    let harness =
        Harness::split_with(SPLIT_CONTEXT, PIPELINE_MODE, PIPELINE_MODE.copies(), None).await;
    assert_eq!(
        harness.gate.loader.need(),
        Some(LoadNeed {
            context_tokens: SPLIT_CONTEXT,
            mib: need.clone(),
            source: NeedSource::LowerBound,
        })
    );
    harness.fake.with(|state| {
        state.gpu.non_compute_mib = WORKER_MIB + FREE_AFTER_MIB - (need[0] - 1);
        state.more_gpus[0].non_compute_mib = WORKER_MIB + FREE_AFTER_MIB - (need[1] - 1);
    });
    const GPU_1_SHORT: &str = "GPU 1 (GPU-00000001…) has 9,776 MiB free; its share of the \
                               weights needs at least 9,777 MiB before the 933,888-token \
                               context. No compute process accounts for the memory in use on \
                               GPU 1: it is non-compute GPU memory use (display or graphics).";
    harness
        .dispatch_while(async {
            harness.clock.slept(1).await;
            assert_eq!(
                harness.waiting().unwrap(),
                format!(
                    "GPU 0 (GPU-00000000…) has 10,515 MiB free; its share of the weights and \
                     projector needs at least 10,516 MiB before the 933,888-token context. No \
                     compute process accounts for the memory in use on GPU 0: it is \
                     non-compute GPU memory use (display or graphics). {GPU_1_SHORT}"
                )
            );
            harness.fake.with(|state| state.gpu.non_compute_mib -= 1);
            harness.clock.poll_for(Duration::from_secs(5)).await;
            assert_eq!(
                harness.waiting().unwrap(),
                format!("{GPU_1_SHORT} {WITHOUT_GPU_1}")
            );
            harness
                .fake
                .with(|state| state.more_gpus[0].non_compute_mib -= 1);
            harness.clock.advance(Duration::from_secs(5));
        })
        .await
        .unwrap();
    assert_eq!(harness.fake.load_requests(), 1);
}

#[tokio::test]
async fn a_split_load_needs_the_host_floor_and_its_pinned_graph_inputs_until_it_is_loaded() {
    // 16 GiB, and the one pinned copy of the graph inputs without pipeline
    // parallelism, 271 bytes a token and 21,105,984 more: 16.26 GiB, which
    // reads as 16.3 so it never reads as less.
    let floor = 16 * 1024 * 1024 + (271 * u64::from(SPLIT_CONTEXT) + 21_105_984).div_ceil(1024);
    assert_eq!(floor, 17_044_980);
    let harness = Harness::split(SPLIT_CONTEXT).await;
    harness
        .fake
        .with(|state| state.gpu.available_ram_kib = floor - 1);
    assert_eq!(
        harness.dispatch().await.unwrap_err(),
        "llama.cpp needs 16.3 GiB of available system memory"
    );
    assert_eq!(harness.fake.load_requests(), 0);

    // A waiting dispatch waits it out with the same figure.
    harness.fake.with(|state| {
        state.gpu.available_ram_kib = floor;
        state.more_gpus[0].foreign = python(600);
    });
    harness
        .dispatch_while(async {
            harness.clock.slept(1).await;
            harness
                .fake
                .with(|state| state.gpu.available_ram_kib = floor - 104_858);
            harness.clock.poll_for(Duration::from_secs(5)).await;
            assert_eq!(
                harness.waiting().unwrap(),
                "llama.cpp needs 16.3 GiB of available system memory; 16.1 GiB is available. \
                 Waiting for system memory."
            );
            harness.fake.with(|state| {
                state.gpu.available_ram_kib = floor;
                state.more_gpus[0].foreign.clear();
            });
            harness.clock.advance(Duration::from_secs(5));
        })
        .await
        .unwrap();
    assert_eq!(harness.fake.load_requests(), 1);

    // The loaded model already holds its inputs, so 16 GiB admits the next
    // dispatch.
    harness
        .fake
        .with(|state| state.gpu.available_ram_kib = 16 * 1024 * 1024);
    harness.dispatch().await.unwrap();
    assert_eq!(harness.fake.load_requests(), 1);
}

#[tokio::test]
async fn a_gpu_of_a_split_the_driver_no_longer_lists_refuses_the_dispatch_or_holds_its_wait() {
    const GONE: &str = "GPU 1 (GPU-00000001…) is no longer listed by the NVIDIA driver, so the \
                        model cannot load on it. Run quip engine restart to continue on the \
                        remaining GPUs.";
    // While a turn waits an ordinary restart is refused, so the wait names
    // the forced one.
    const GONE_WAITING: &str = "GPU 1 (GPU-00000001…) is no longer listed by the NVIDIA driver, \
                                so the model cannot load on it. To continue on the remaining \
                                GPUs, run quip engine restart --force, which ends this turn.";
    let harness = Harness::split(SPLIT_CONTEXT).await;
    harness
        .fake
        .with(|state| state.more_gpus[0].unlisted = true);
    assert_eq!(harness.dispatch().await.unwrap_err(), GONE);
    assert_eq!(harness.fake.load_requests(), 0);
    assert_eq!(harness.waiting(), None);

    // A dispatch that already waits keeps waiting: Quip never restarts the
    // engine by itself.
    harness.fake.with(|state| {
        state.more_gpus[0].unlisted = false;
        state.more_gpus[0].foreign = python(600);
    });
    harness
        .dispatch_while(async {
            harness.clock.slept(1).await;
            let message = harness.waiting().unwrap();
            assert!(
                message.starts_with("Another compute job is using GPU 1"),
                "{message}"
            );
            harness
                .fake
                .with(|state| state.more_gpus[0].unlisted = true);
            harness.clock.poll_for(Duration::from_secs(60)).await;
            assert_eq!(harness.waiting().unwrap(), GONE_WAITING);
            assert_eq!(harness.fake.load_requests(), 0);
            harness.fake.with(|state| {
                state.more_gpus[0].unlisted = false;
                state.more_gpus[0].foreign.clear();
            });
            harness.clock.advance(Duration::from_secs(5));
        })
        .await
        .unwrap();
    assert_eq!(harness.fake.load_requests(), 1);
}

#[tokio::test]
async fn a_failed_split_load_names_what_each_gpu_had_free() {
    let harness = Harness::split(SPLIT_CONTEXT).await;
    // A display holds 50 MiB of GPU 1, which its estimated share still
    // admits.
    harness.fake.with(|state| {
        state.load = LoadScript::Fail(1);
        state.more_gpus[0].non_compute_mib = 50;
    });
    assert_eq!(
        harness.dispatch().await.unwrap_err(),
        "model name=local-qwen4 failed to load: its llama.cpp worker exited with code 1; GPU 0 \
         (GPU-00000000…) had 24,066 MiB free and GPU 1 (GPU-00000001…) had 24,016 MiB free. The \
         weights and the 933,888-token context must fit in free GPU memory; free GPU memory or \
         lower context_tokens"
    );
    assert_eq!(harness.fake.load_requests(), 1);

    // Another job takes GPU 1 while the model loads: the failed load waits
    // for it to leave and then out the rest of its interval.
    harness.fake.with(|state| {
        state.more_gpus[0].non_compute_mib = 0;
        state.load_delay = Duration::from_millis(300);
    });
    harness
        .dispatch_while(async {
            eventually("the load request", || harness.fake.load_requests() == 2).await;
            harness
                .fake
                .with(|state| state.more_gpus[0].foreign = python(60));
            harness.clock.slept(1).await;
            let failed = harness.waiting().unwrap();
            assert!(
                failed.starts_with(
                    "model name=local-qwen4 failed to load: its llama.cpp worker exited with \
                     code 1; GPU 0 (GPU-00000000…) had 24,066 MiB free and GPU 1 \
                     (GPU-00000001…) had 24,006 MiB free."
                ),
                "{failed}"
            );
            assert!(
                failed.contains("a change in the GPUs' compute processes"),
                "{failed}"
            );
            harness.clock.poll_for(Duration::from_secs(5)).await;
            assert_eq!(
                harness.waiting().unwrap(),
                format!(
                    "Another compute job is using GPU 1 (GPU-00000001…). Process 48213 \
                     (python3) uses 60 MiB on GPU 1. {WITHOUT_GPU_1}"
                )
            );
            harness.fake.with(|state| {
                state.more_gpus[0].foreign.clear();
                state.load = LoadScript::Succeed;
            });
            harness.clock.poll_for(Duration::from_secs(290)).await;
            assert_eq!(harness.fake.load_requests(), 2);
            assert_eq!(harness.waiting().unwrap(), failed);
            harness.clock.advance(Duration::from_secs(5));
        })
        .await
        .unwrap();
    assert_eq!(harness.fake.load_requests(), 3);
}

/// GPU 1's worker VRAM after a full load of the split, and its free memory
/// then.
const GPU_1_LOAD: FullLoad = FullLoad {
    worker_mib: 22_150,
    free_after_mib: 2_060,
};

/// The split harness, with GPU 1 holding [`GPU_1_LOAD`] when loaded.
async fn split_with_gpu_1_load() -> Harness {
    let harness = Harness::split(SPLIT_CONTEXT).await;
    harness.fake.with(|state| {
        let gpu = &mut state.more_gpus[0];
        gpu.worker_mib = Some(GPU_1_LOAD.worker_mib);
        gpu.idle_free_mib = GPU_1_LOAD.worker_mib + GPU_1_LOAD.free_after_mib;
    });
    harness
}

#[tokio::test]
async fn a_full_split_load_records_each_gpu_and_the_next_load_needs_each_measurement() {
    let harness = split_with_gpu_1_load().await;
    harness.dispatch().await.unwrap();
    let gpu_0 = FullLoad {
        worker_mib: WORKER_MIB,
        free_after_mib: FREE_AFTER_MIB,
    };
    assert_eq!(harness.recorded(), Some(vec![gpu_0, GPU_1_LOAD]));
    // Each GPU's worker VRAM and the reserve, which both loads left free.
    assert_eq!(
        harness.gate.loader.need(),
        Some(LoadNeed {
            context_tokens: SPLIT_CONTEXT,
            mib: vec![WORKER_MIB + 1_024, GPU_1_LOAD.worker_mib + 1_024],
            source: NeedSource::Measured,
        })
    );

    // After an idle unload, a display on GPU 1 holds the next load.
    harness.fake.control().unload(MODEL).await.unwrap();
    harness.fake.wait_for("unloaded").await;
    harness.fake.with(|state| {
        state.more_gpus[0].non_compute_mib =
            GPU_1_LOAD.worker_mib + GPU_1_LOAD.free_after_mib - 23_173;
    });
    harness
        .dispatch_while(async {
            harness.clock.slept(1).await;
            assert_eq!(
                harness.waiting().unwrap(),
                format!(
                    "GPU 1 (GPU-00000001…) has 23,173 MiB free; its share of the 933,888-token \
                     context needs 23,174 MiB. No compute process accounts for the memory in use \
                     on GPU 1: it is non-compute GPU memory use (display or graphics). \
                     {WITHOUT_GPU_1}"
                )
            );
            harness
                .fake
                .with(|state| state.more_gpus[0].non_compute_mib -= 1);
            harness.clock.advance(Duration::from_secs(5));
        })
        .await
        .unwrap();
    assert_eq!(harness.fake.load_requests(), 2);
}

#[tokio::test]
async fn a_split_load_beside_another_compute_job_on_any_gpu_records_nothing() {
    let harness = split_with_gpu_1_load().await;
    // The other job starts on GPU 1 while the model loads.
    harness
        .fake
        .with(|state| state.load_delay = Duration::from_millis(300));
    harness
        .dispatch_while(async {
            eventually("the load request", || harness.fake.load_requests() == 1).await;
            harness.fake.with(|state| {
                state.more_gpus[0].idle_free_mib += 600;
                state.more_gpus[0].foreign = python(600);
            });
            harness.clock.slept(1).await;
            harness
                .fake
                .with(|state| state.more_gpus[0].foreign.clear());
            harness.clock.advance(Duration::from_secs(5));
        })
        .await
        .unwrap();
    assert_eq!(harness.recorded(), None);
    assert_eq!(harness.fake.unload_requests(), 0);
}

#[tokio::test]
async fn a_worker_below_its_record_on_one_gpu_of_a_split_is_unloaded_and_names_the_gpu() {
    let harness = split_with_gpu_1_load().await;
    harness.dispatch().await.unwrap();
    harness.fake.control().unload(MODEL).await.unwrap();
    harness.fake.wait_for("unloaded").await;
    // The router sends no memory report and the file-backed RSS looks
    // full, but GPU 1's worker sits 175 MiB below its record, past the 128
    // MiB band.
    harness.fake.with(|state| {
        state.memory = None;
        state.more_gpus[0].worker_mib = Some(GPU_1_LOAD.worker_mib - 175);
    });
    // The same load fit before, so the dispatch waits.
    let mut dispatch = Box::pin(harness.dispatch());
    tokio::select! {
        result = &mut dispatch => panic!("a spilled load must wait, not end with {result:?}"),
        () = harness.clock.slept(1) => {}
    }
    let message = harness.waiting().unwrap();
    drop(dispatch);
    assert!(
        message.starts_with(
            "llama.cpp put part of local-qwen4 on the CPU: the worker holds 21,975 MiB of GPU 1 \
             (GPU-00000001…); the last full load of this context held 22,150 MiB there, and a \
             full load holds at least 22,022 MiB, so Quip unloaded it."
        ),
        "{message}"
    );
    assert!(
        message.contains("a change in the GPUs' compute processes"),
        "{message}"
    );
    // The idle unload and the spilled load's.
    assert_eq!(harness.fake.unload_requests(), 2);
    assert_eq!(harness.fake.status(), "unloaded");
    assert_eq!(harness.fake.with(|state| state.workers.len()), 2);
    // A spilled load never replaces the records.
    assert_eq!(harness.recorded().unwrap()[1], GPU_1_LOAD);
}

#[tokio::test]
async fn single_gpu_shared_load_reserves_graph_inputs_and_checkpoints_once() {
    use crate::capacity::{elastic::KvCache, plan::LinuxLayout};
    use crate::engine::llama::tests::{device, fixture, unreadable_gpu};

    let root = private_temp();
    let mut model = fixture(root.path());
    std::fs::write(&model.executable, []).unwrap();
    model.context_tokens = 65_536;
    let devices = device(unreadable_gpu());
    let worker = LinuxLayout::shared(2, KvCache::F16, 135_168).unwrap();
    // Both slots use the physical pool, including the safety margin.
    let inputs = 21_105_984 + 271 * 2 * 135_168;
    let checkpoints = (2 * 8 * 631 * MIB).div_ceil(10);
    let extra = inputs + checkpoints;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    assert_eq!(model.shared_fit_on(worker, &devices).unwrap().2, extra);
    let staged = model
        .prepare_inventory(Some(&devices), &[], worker)
        .await
        .unwrap();
    assert!(staged.split.is_none());
    let mut harness = Harness::gpu_sized(
        FULL_RSS_KIB,
        None,
        timing(),
        private_temp(),
        model.context_tokens,
        Some(ESTIMATE),
    )
    .await;
    let loader = &mut harness.gate.loader;
    assert_eq!(loader.minimum_ram_kib(true), MINIMUM_AVAILABLE_RAM_KIB);
    loader.pool = staged.pool;
    let floor = MINIMUM_AVAILABLE_RAM_KIB + extra.div_ceil(1024);
    assert_eq!(loader.minimum_ram_kib(true), floor);
    assert_eq!(loader.minimum_ram_kib(false), MINIMUM_AVAILABLE_RAM_KIB);

    // At the ordinary floor a cold fallback is still possible. Reaching
    // the shared floor admits the larger worker and resets the count.
    let mut dispatch = Dispatch {
        cold_short: Some(0),
        ..Default::default()
    };
    for (available, count) in [(MINIMUM_AVAILABLE_RAM_KIB, 1), (floor - 1, 2), (floor, 0)] {
        harness
            .fake
            .with(|state| state.gpu.available_ram_kib = available);
        let result = loader
            .admit(loader.need(), Target::Load, None, &mut dispatch)
            .await;
        assert_eq!(dispatch.cold_short, Some(count));
        if available < floor {
            assert!(matches!(result, Ok(Admit::Wait(_))));
            dispatch.waited = true;
        } else {
            assert!(matches!(result, Ok(Admit::Go(_))));
        }
    }
}

#[tokio::test]
async fn cold_shared_refit_retries_only_when_the_ordinary_split_fits_consecutively() {
    use crate::capacity::{elastic::KvCache, plan::LinuxLayout};
    use crate::engine::llama::tests::{fixture, two_gpus, unreadable_gpu};

    let root = private_temp();
    let mut model = fixture(root.path());
    std::fs::write(&model.executable, []).unwrap();
    model.context_tokens = 262_144;
    let mut devices = two_gpus(unreadable_gpu());
    devices.gpus[1].limit_mib = Some(14_247); // 58% of 24,564 MiB
    let worker = LinuxLayout::shared(4, KvCache::F16, 528_384).unwrap();
    let staged = model
        .prepare_inventory(Some(&devices), &[], worker)
        .await
        .unwrap();
    let mut harness = Harness::split(model.context_tokens).await;
    harness.fake.with(|state| {
        state.gpu.uuid.clone_from(&devices.gpus[0].uuid);
        state.more_gpus[0].uuid.clone_from(&devices.gpus[1].uuid);
        state.more_gpus[0].limit_mib = devices.gpus[1].limit_mib;
    });
    let loader = &mut harness.gate.loader;
    loader.offload.as_mut().unwrap().split = staged.split;
    loader.pool = staged.pool;
    let ordinary = loader.pool.as_ref().unwrap().ordinary.as_ref().unwrap();
    // At the same chat window, the shared 27/15 split puts one more
    // block on GPU 0 than the 26/16 ordinary worker.
    let context = u64::from(model.context_tokens);
    assert_eq!(ordinary.need.mib, [17_433, 10_685]);
    assert_eq!(ordinary.host_bytes, PIPELINE_MODE.host_bytes(context));
    assert_eq!(
        forecast_mib(
            &ESTIMATE,
            context,
            loader.offload.as_ref().unwrap().split.as_ref()
        ),
        [17_806, 10_312]
    );

    let mut dispatch = Dispatch {
        cold_short: Some(0),
        ..Default::default()
    };
    // The second reading would fit only with the wrong split. It must
    // reset the count even though the shared pool is still too large.
    for (free, count) in [
        ([17_600, 20_000], 1),
        ([20_000, 10_500], 0),
        ([17_600, 20_000], 1),
        ([17_600, 20_000], 2),
        ([17_600, 20_000], LOW_RESERVE_READINGS),
    ] {
        harness.fake.with(|state| {
            state.gpu.idle_free_mib = free[0];
            state.more_gpus[0].idle_free_mib = free[1];
        });
        let result = loader
            .admit(loader.need(), Target::Load, None, &mut dispatch)
            .await;
        assert_eq!(dispatch.cold_short, Some(count));
        if count == LOW_RESERVE_READINGS {
            assert!(matches!(result, Err(LoadError::SmallerPool)));
        } else {
            assert!(matches!(result, Ok(Admit::Wait(_))));
            dispatch.waited = true;
        }
    }
    assert_eq!(harness.fake.load_requests(), 0);
}

mod fixed_slots {
    mod routes;
    use super::*;
    use crate::capacity::elastic::KvCache;
    use crate::engine::{
        llama::FixedSlots,
        pool::{Ledger, Request},
    };
    use serde_json::{Value, json};
    use std::sync::atomic::Ordering;

    fn properties() -> Value {
        properties_for(CONTEXT)
    }

    fn properties_for(window: u32) -> Value {
        json!({"model_alias":MODEL,"total_slots":2,"endpoint_slots":true,"is_sleeping":false,
            "default_generation_settings":{"n_ctx":window}})
    }

    fn idle() -> Value {
        idle_slots(CONTEXT)
    }

    fn idle_slots(window: u32) -> Value {
        json!([{"id":0,"is_processing":false,"n_ctx":window},
            {"id":1,"is_processing":false,"n_ctx":window,"id_task":22}])
    }

    async fn staged_for(window: u32, cache: KvCache, bytes: [u64; 2]) -> Harness {
        let prepared = crate::engine::llama::staging::fixed_pair_fixture(window, cache);
        let mut harness = Harness::split(window).await;
        harness.gate.loader.offload.as_mut().unwrap().split = prepared.split;
        harness.gate.loader = harness.gate.loader.with_pool(prepared.pool);
        assert_eq!(harness.gate.loader.fixed_count(), Some(2));
        // Per-card allocations are independent of the loader's budget.
        let mut memory = split_memory(&[20, 22], 2 * u64::from(window), 1);
        for (index, count) in bytes.into_iter().enumerate() {
            memory["devices"][index]["context"] = json!(count);
        }
        harness.fake.with(|state| {
            state.memory = Some(memory);
            state.properties = properties_for(window);
            state.slots = idle_slots(window);
        });
        harness
    }

    async fn staged() -> Harness {
        staged_for(CONTEXT, KvCache::Q8, [2_575_910_784, 2_575_320_960]).await
    }

    async fn loaded() -> Harness {
        let harness = staged().await;
        harness.dispatch().await.unwrap();
        harness
    }

    #[tokio::test]
    async fn independent_slots_require_a_matching_window_and_the_exact_resident_cache() {
        const SLOT: u32 = 131_072;
        // CUDA0 carries every attention block and the one recurrent state.
        const BYTES: u64 = 3_421_601_792;
        for fault in 0..5 {
            let prepared = crate::engine::llama::staging::independent_fixture();
            assert!(prepared.split.is_none());
            let pool = prepared.pool.unwrap();
            assert_eq!(pool.context_bytes, [BYTES]);
            assert_eq!(pool.free_mib.len(), 1);
            let mut memory = full_offload_memory();
            memory["n_ctx"] = json!(SLOT);
            memory["devices"][0]["context"] = json!(BYTES);
            if fault == 1 {
                memory["devices"][0]["context"] = json!(BYTES - 1);
            }
            if fault == 2 {
                memory["devices"][1]["context"] = json!(1);
            }
            let mut harness = Harness::gpu_sized(
                FULL_RSS_KIB,
                Some(memory),
                timing(),
                private_temp(),
                SLOT,
                Some(ESTIMATE),
            )
            .await;
            harness.gate.loader = harness.gate.loader.with_pool(Some(pool));
            assert_eq!(harness.gate.loader.fixed_count(), Some(1));
            harness.fake.with(|state| {
                state.properties = properties_for(SLOT);
                state.properties["total_slots"]=json!(if fault==3 {2} else {1});
                state.slots=json!([{"id":0,"is_processing":false,"n_ctx":if fault==4 {SLOT/2} else {SLOT}}]);
            });
            if matches!(fault, 1 | 2) {
                let error = harness.dispatch().await.unwrap_err();
                assert!(error.contains("expected context allocation"), "{error}");
                assert_eq!(harness.fake.unload_requests(), 1);
                continue;
            }
            harness.dispatch().await.unwrap();
            let gate = Arc::new(harness.gate);
            let _pool = FixedPool::new(&gate).unwrap();
            let _lease = gate.acquire().unwrap();
            let _fixed = gate.activity.hold_fixed();
            let binding = FixedSlots::bind(gate).await;
            if fault == 0 {
                let binding = binding.unwrap();
                let reserved = binding
                    .reserve(Request {
                        tokens: u64::from(SLOT),
                        ..request()
                    })
                    .await
                    .unwrap();
                assert_eq!(reserved.slot(), 0);
                drop(reserved);
                assert!(binding.reserve(request()).await.is_err());
            } else {
                assert!(binding.is_err());
            }
        }
    }

    #[tokio::test]
    async fn the_cold_forecast_does_not_replace_the_live_reserve_on_each_gpu() {
        for limit in [None, Some(WORKER_MIB)] {
            let harness = staged().await;
            harness.fake.with(|state| {
                state.more_gpus[0].limit_mib = limit;
                state.gpu.idle_free_mib = WORKER_MIB + 1_088;
                state.more_gpus[0].idle_free_mib = WORKER_MIB + 1_087;
            });
            let (error, worker) = blocked(&harness).await;
            assert!(
                error.contains("1,088 MiB") && error.contains("1,087 MiB remain on GPU 1"),
                "{error}"
            );
            assert_eq!(harness.recorded().unwrap()[1].free_after_mib, 1_087);
            assert_eq!(harness.fake.unload_requests(), 0);
            harness
                .fake
                .with(|state| state.more_gpus[0].idle_free_mib += 1);
            harness.dispatch().await.unwrap();
            assert_eq!(harness.fake.load_requests(), 1);
            assert_eq!(harness.fake.model_pid(), Some(worker));
        }
    }

    #[tokio::test]
    async fn temporary_use_by_a_sibling_does_not_unload_the_checked_worker() {
        let harness = loaded().await;
        let worker = harness.fake.model_pid().unwrap();
        let _sibling = harness.gate.acquire().unwrap();
        harness.fake.with(|state| {
            state.processing = 1;
            state.slots[0]["is_processing"] = json!(true);
            state.slots[0]["id_task"] = json!(23);
            state.gpu.worker_mib = Some(state.gpu.idle_free_mib - 1_087);
        });
        let error = harness.dispatch().await.unwrap_err();
        assert!(error.contains("1,087 MiB remain on GPU 0"), "{error}");
        assert_eq!(harness.fake.unload_requests(), 0);
        harness
            .fake
            .with(|state| state.gpu.worker_mib = Some(WORKER_MIB));
        harness.dispatch().await.unwrap();
        assert_eq!(harness.fake.model_pid(), Some(worker));
        assert_eq!(harness.fake.load_requests(), 1);
    }

    #[tokio::test]
    async fn a_late_slot_budget_violation_drains_the_sibling_then_releases_once() {
        let harness = staged().await;
        harness
            .fake
            .with(|state| state.more_gpus[0].limit_mib = Some(WORKER_MIB));
        harness.dispatch().await.unwrap();
        let gate = Arc::new(harness.gate);
        let _pool = FixedPool::new(&gate).unwrap();
        let lease = gate.acquire().unwrap();
        let fixed = gate.activity.hold_fixed();
        let checked = FixedSlots::bind(gate.clone()).await.unwrap();
        let mut sibling = checked.reserve(request()).await.unwrap();
        sibling.dispatched();
        let worker = harness.fake.model_pid().unwrap();
        harness.fake.with(|state| {
            state.processing = 1;
            state.slots[0]["is_processing"] = json!(true);
            state.slots[0]["id_task"] = json!(23);
            state.more_gpus[0].worker_mib = Some(WORKER_MIB + 1);
        });
        assert!(matches!(
            checked.reserve(request()).await,
            Err(LlamaError::Admission(_))
        ));
        assert!(gate.activity.retiring());
        assert!(gate.check_dispatch().await.is_err());
        assert!(checked.reserve(request()).await.is_err());
        assert_eq!(checked.ledger().activity().in_flight, 1);
        assert_eq!(harness.fake.unload_requests(), 0);
        assert_eq!(harness.fake.model_pid(), Some(worker));
        sibling.finish(1024);
        harness.fake.with(|state| {
            state.processing = 0;
            state.slots = idle();
        });
        drop(lease);
        tokio::task::yield_now().await;
        assert_eq!(harness.fake.unload_requests(), 0);
        drop(fixed);
        await_retirement(&gate, &harness.fake).await;
        assert!(checked.ledger().activity().drained());
    }

    #[tokio::test]
    async fn a_matching_cache_total_on_the_wrong_cards_fails_placement() {
        let harness = staged().await;
        harness.fake.with(|state| {
            let rows = &mut state.memory.as_mut().unwrap()["devices"];
            let first = rows[0]["context"].take();
            rows[0]["context"] = rows[1]["context"].take();
            rows[1]["context"] = first;
        });
        let (error, worker) = blocked(&harness).await;
        assert!(error.contains("context allocation on each GPU"), "{error}");
        assert_eq!(harness.recorded(), None);
        assert_unloaded(&harness, worker).await;
    }

    #[tokio::test]
    async fn an_ordinary_split_keeps_its_existing_post_load_policy() {
        let harness = Harness::split(CONTEXT).await;
        harness
            .fake
            .with(|state| state.more_gpus[0].idle_free_mib = WORKER_MIB + 1_087);
        harness.dispatch().await.unwrap();
        assert_eq!(harness.recorded().unwrap()[1].free_after_mib, 1_087);
    }

    #[tokio::test]
    async fn a_fixed_worker_requires_a_budget_and_complete_live_readings() {
        let mut harness = staged().await;
        let pool = harness.gate.loader.pool.take();
        let error = harness.dispatch().await.unwrap_err();
        assert!(error.contains("no staged memory budget"), "{error}");
        assert_eq!(harness.fake.load_requests(), 0);
        harness.gate.loader.pool = pool;
        harness.dispatch().await.unwrap();
        harness.fake.with(|state| state.more_gpus.clear());
        let error = harness.dispatch().await.unwrap_err();
        assert!(error.contains("every GPU"), "{error}");
        assert_eq!(harness.fake.unload_requests(), 0);
    }

    fn request() -> Request {
        let session = quip_types::SessionId::new();
        Request {
            root: session,
            session,
            tokens: u64::from(CONTEXT),
            copy: 0,
            exclusive: false,
        }
    }

    async fn interrupted(ledger: &Ledger) {
        let mut held = ledger.acquire(request()).await.unwrap();
        held.dispatched();
        drop(held);
        assert_eq!(ledger.activity().draining, 1);
    }

    #[tokio::test]
    async fn an_idle_snapshot_alone_never_releases_an_interrupted_slot() {
        let harness = loaded().await;
        let gate = Arc::new(harness.gate);
        let checked = FixedSlots::bind(gate.clone()).await.unwrap();
        let ledger = checked.ledger();
        interrupted(ledger).await;
        let mut sibling = checked.reserve(request()).await.unwrap();
        sibling.dispatched();
        assert_eq!(sibling.slot(), 0);
        harness.fake.with(|state| {
            state.processing = 2;
            state.slots[0]["is_processing"] = json!(true);
            state.slots[0]["id_task"] = json!(23);
            state.slots[1]["is_processing"] = json!(true);
        });
        let again = FixedSlots::bind(gate).await.unwrap();
        assert_eq!(again.active().await.unwrap(), 3);
        assert_eq!(ledger.drains().len(), 1);
        harness.fake.with(|state| {
            state.processing = 1;
            state.slots[1]["is_processing"] = json!(false);
            state.deferred = 1;
        });
        assert!(checked.active().await.is_err());
        assert_eq!(ledger.drains().len(), 1);
        harness.fake.with(|state| state.deferred = 0);
        assert_eq!(again.active().await.unwrap(), 1);
        assert_eq!(ledger.drains().len(), 1);
        assert_eq!(ledger.activity().in_flight, 1);
        sibling.finish(1024);
        assert_eq!(ledger.activity().draining, 1);
    }

    #[tokio::test]
    async fn a_selected_slot_must_agree_with_the_worker_before_dispatch() {
        let harness = loaded().await;
        let checked = FixedSlots::bind(Arc::new(harness.gate)).await.unwrap();
        harness.fake.with(|state| state.processing = 1);
        assert!(matches!(
            checked.reserve(request()).await,
            Err(LlamaError::Busy)
        ));
        harness
            .fake
            .with(|state| state.slots[1]["is_processing"] = json!(true));
        assert!(matches!(
            checked.reserve(request()).await,
            Err(LlamaError::Busy)
        ));
        assert!(checked.ledger().activity().drained());
    }

    #[tokio::test]
    async fn malformed_or_changed_observations_cannot_clear_a_slot() {
        let harness = loaded().await;
        let gate = Arc::new(harness.gate);
        let checked = FixedSlots::bind(gate.clone()).await.unwrap();
        interrupted(checked.ledger()).await;
        for (key, value) in [
            ("model_alias", json!("other")),
            ("is_sleeping", json!(true)),
            ("total_slots", json!(1)),
            ("endpoint_slots", json!(false)),
            ("default_generation_settings", json!({"n_ctx":2*CONTEXT})),
            ("default_generation_settings", json!([CONTEXT])),
        ] {
            harness.fake.with(|state| {
                state.properties = properties();
                state.properties[key] = value;
            });
            assert!(checked.active().await.is_err());
        }
        // The values agree by position but the server did not name them.
        harness.fake.with(|state| {
            state.properties = json!([MODEL, 2, true, false, {"n_ctx": CONTEXT}]);
        });
        assert!(checked.active().await.is_err());
        harness.fake.with(|state| state.properties = properties());
        for broken in [
            json!(null),
            json!([[0, CONTEXT, false, null, null], idle()[1]]),
            json!([idle()[0]]),
            json!([idle()[0], idle()[0]]),
            json!([idle()[1], idle()[0]]),
            json!([idle()[0],{"id":2,"is_processing":false,"n_ctx":CONTEXT}]),
            json!([idle()[0],{"id":1,"is_processing":false,"n_ctx":4096}]),
            json!([idle()[0],{"id":1,"n_ctx":CONTEXT}]),
            json!([{"id":0,"is_processing":true,"n_ctx":CONTEXT},idle()[1]]),
        ] {
            harness.fake.with(|state| state.slots = broken);
            assert!(checked.active().await.is_err());
        }
        harness.fake.with(|state| {
            state.slots = idle();
            state.status = "unloaded";
        });
        assert!(checked.active().await.is_err());
        harness.fake.with(|state| state.status = "loaded");
        gate.accepting.store(false, Ordering::Release);
        assert!(checked.active().await.is_err());
        assert_eq!(checked.ledger().drains().len(), 1);
        assert_eq!(harness.fake.load_requests(), 1);
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[tokio::test]
    async fn calibration_memory_tracks_each_unexpected_worker_until_exit() {
        use std::{os::unix::fs::symlink, process::Stdio};
        for count in 1..=2 {
            let mut harness = loaded().await;
            let mut children = Vec::new();
            harness.gate.loader.router_pid = std::process::id();
            for _ in 0..count {
                let child = tokio::process::Command::new("/bin/cat")
                    .env_clear()
                    .process_group(0)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .kill_on_drop(true)
                    .spawn()
                    .unwrap();
                let pid = child.id().unwrap();
                harness.fake.with(|state| {
                    let root = &state.proc.as_ref().unwrap().root;
                    symlink(format!("/proc/{pid}"), root.join(pid.to_string())).unwrap();
                });
                children.push(child);
            }
            let gate = Arc::new(harness.gate);
            let _pool = FixedPool::new(&gate).unwrap();
            let worker = gate.loader.state.lock().await.worker.unwrap();
            assert!(gate.slots.workers_gone());
            assert!(
                gate.loader
                    .probe_memory(worker, &gate.slots)
                    .await
                    .is_none()
            );
            gate.slots.close();
            while let Some(mut child) = children.pop() {
                assert!(!gate.slots.workers_gone());
                drop(child.stdin.take());
                assert!(child.wait().await.unwrap().success());
            }
            assert!(gate.slots.workers_gone());
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[tokio::test]
    async fn later_worker_checks_track_a_replacement_outside_the_router_group() {
        use std::{os::unix::fs::symlink, process::Stdio};

        for capped in [false, true] {
            let mut harness = loaded().await;
            // Only the replacement appears as our child in this private
            // process list. Keep its real start time and separate group.
            let mut child = tokio::process::Command::new("/bin/cat")
                .env_clear()
                .process_group(0)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let pid = child.id().unwrap();
            harness.gate.loader.router_pid = std::process::id();
            harness.fake.with(|state| {
                let root = &state.proc.as_ref().unwrap().root;
                symlink(format!("/proc/{pid}"), root.join(pid.to_string())).unwrap();
                if capped {
                    state.more_gpus[0].limit_mib = Some(WORKER_MIB);
                }
            });
            let gate = Arc::new(harness.gate);
            let _pool = FixedPool::new(&gate).unwrap();
            let lease = gate.acquire().unwrap();
            assert!(gate.slots.workers_gone());
            if capped {
                let worker = gate.loader.state.lock().await.worker.unwrap();
                assert!(matches!(
                    gate.loader.fixed_dispatch(&gate, worker).await,
                    Err(LlamaError::Admission(_))
                ));
            } else {
                assert!(matches!(
                    FixedSlots::bind(gate.clone()).await,
                    Err(LlamaError::InvalidStatus)
                ));
            }
            drop(lease);
            if capped {
                await_retirement(&gate, &harness.fake).await;
            }
            gate.slots.close();
            assert!(!gate.slots.workers_gone(), "capped={capped}");
            drop(child.stdin.take());
            assert!(
                tokio::time::timeout(Duration::from_secs(5), child.wait())
                    .await
                    .unwrap()
                    .unwrap()
                    .success()
            );
            assert!(gate.slots.workers_gone());
        }
    }

    #[tokio::test]
    async fn a_worker_change_invalidates_a_pending_idle_sample() {
        let harness = loaded().await;
        let gate = Arc::new(harness.gate);
        let checked = FixedSlots::bind(gate.clone()).await.unwrap();
        interrupted(checked.ledger()).await;
        let before = harness.fake.with(|state| state.slot_reads);
        let change = async {
            while harness.fake.with(|state| state.slot_reads) == before {
                tokio::task::yield_now().await;
            }
            let pid = harness.fake.model_pid().unwrap();
            let stat = harness.fake.with(|state| {
                state
                    .proc
                    .as_ref()
                    .unwrap()
                    .root
                    .join(pid.to_string())
                    .join("stat")
            });
            let original = std::fs::read_to_string(&stat).unwrap();
            std::fs::write(stat, original.replace(&format!("{pid}77 "), "42 ")).unwrap();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(checked.active(), change)
        })
        .await
        .unwrap();
        assert!(result.is_err());
        assert_eq!(checked.ledger().drains().len(), 1);
        assert!(FixedSlots::bind(gate).await.is_err());
    }

    #[tokio::test]
    async fn ordinary_and_unowned_workers_never_supply_a_fixed_ledger() {
        let harness = Harness::split(CONTEXT).await;
        harness.dispatch().await.unwrap();
        assert!(FixedSlots::bind(Arc::new(harness.gate)).await.is_err());
        assert_eq!(harness.fake.with(|state| state.slot_reads), 0);
        let mut harness = loaded().await;
        harness.gate.loader.router.owned = Arc::new(|| false);
        assert!(FixedSlots::bind(Arc::new(harness.gate)).await.is_err());
        assert_eq!(harness.fake.with(|state| state.slot_reads), 0);
    }
}
