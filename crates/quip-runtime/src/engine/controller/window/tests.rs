//! Exercise real stop, launch and lease transitions with a CPU-only
//! fixture router. No worker loads weights or queries a physical GPU.

use super::*;
use crate::{
    capacity::{
        self, CapacityProbeReport, FullContextUsage, ProbeDecision, ProbeStep, ProbeStepKind,
        ProbeStepOutcome,
        host::gpu::tests::{FIRST, FakeGpus, device},
    },
    engine::{
        linux_managed::RouterLaunch,
        linux_provision,
        llama::tests::linux::{launch_failing_router, launch_fixture_router},
    },
    settings::ManagedLlamaSettings,
};
use std::{fs, os::unix::fs::DirBuilderExt, path::PathBuf, sync::atomic::AtomicUsize};

struct Fixture {
    _root: tempfile::TempDir,
    paths: RuntimePaths,
    controller: EngineController,
    routes: Arc<EngineRoutes>,
    model: String,
    report: PathBuf,
    full_dir: Arc<Mutex<PathBuf>>,
    launches: Arc<AtomicUsize>,
    fail: Arc<AtomicUsize>,
    pause: Arc<tokio::sync::Semaphore>,
}

fn private(path: PathBuf) -> PathBuf {
    fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
    path.canonicalize().unwrap()
}

async fn bounded<T>(work: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), work)
        .await
        .expect("window transition timed out")
}

impl Fixture {
    async fn start() -> Self {
        Self::start_with_context(None).await
    }

    async fn start_with_context(context_tokens: Option<u32>) -> Self {
        let root = tempfile::tempdir().unwrap();
        let state = private(root.path().join("state"));
        let config = private(root.path().join("config"));
        let runtimes = private(root.path().join("routers"));
        let (plan, _) = ManagedLlamaPlan::fixture(
            config.clone(),
            state.clone(),
            ManagedLlamaSettings {
                context_tokens,
                output_tokens: Some(2048),
                ..Default::default()
            },
            std::env::current_exe().unwrap(),
        );
        let paths = RuntimePaths::new(state.clone(), config).unwrap();
        linux_provision::sparse_installed_fixture(&state.join("llama-environments"));
        let plan = plan.with_inventory(Arc::new(FakeGpus {
            devices: vec![device(
                FIRST,
                "NVIDIA GeForce RTX 4090",
                "8.9",
                24_564,
                "595.91.07",
            )],
            details: Some(Vec::new()),
            ..FakeGpus::default()
        }));
        let (target, gpus) = plan.probe_target().await.unwrap();
        let model = target.profile.model.clone();
        let mut load = ProbeStep::new(ProbeStepKind::Load, ProbeStepOutcome::Passed);
        load.context_tokens = Some(FULL_CONTEXT_TOKENS);
        load.effective_context_tokens = Some(FULL_CONTEXT_TOKENS);
        load.min_gpu_free_bytes = Some(1 << 30);
        load.min_host_available_bytes = Some(8 << 30);
        load.placement = Some(capacity::PlacementFacts {
            verdict: capacity::PlacementVerdict::Spilled,
            signals: vec![capacity::PlacementSignal::MemoryReport],
            worker_vram_bytes: None,
            expected_vram_bytes: None,
            rss_file_bytes: None,
            gpu_free_bytes: load.min_gpu_free_bytes,
        });
        let mut step = ProbeStep::new(ProbeStepKind::Validate, ProbeStepOutcome::Passed);
        step.context_tokens = Some(FULL_CONTEXT_TOKENS);
        step.min_gpu_free_bytes = load.min_gpu_free_bytes;
        step.min_host_available_bytes = load.min_host_available_bytes;
        step.prompt_tokens = Some(FULL_CONTEXT_MIN_INPUT);
        step.full_context = Some(FullContextUsage {
            backend_input: FULL_CONTEXT_MIN_INPUT,
            output_limit: FULL_CONTEXT_OUTPUT,
            generated: 17,
        });
        let latest = capacity::write_full_context_report(
            &state,
            &CapacityProbeReport {
                schema_version: capacity::CAPACITY_RECORD_SCHEMA_VERSION,
                run_id: "window-fixture".into(),
                probe_version: capacity::probe::search::PROBE_VERSION,
                build: crate::build_identity().to_string(),
                measured_at_ms: crate::now_ms(),
                duration_ms: 1000,
                profile: target.full_context_profile(),
                host_facts: gpus.host.fingerprint_facts(),
                conditions: Default::default(),
                steps: vec![load, step],
                memory_model: None,
                vram_model: None,
                decision: ProbeDecision {
                    context_tokens: FULL_CONTEXT_TOKENS,
                    output_tokens: FULL_CONTEXT_OUTPUT,
                    instances: 1,
                    parallel: 1,
                    quantization: None,
                    ple_ssd_offload: false,
                    limited_by: "model limit".into(),
                    reasons: Vec::new(),
                },
                alternatives: Vec::new(),
                quantizations: Vec::new(),
                devices: Vec::new(),
                tensor_split: Vec::new(),
                pipeline: None,
            },
        )
        .unwrap();
        // Admission uses the profile copy even when the CLI still has
        // its latest report for this model.
        let key = target.full_context_profile().digest();
        let report = latest.with_file_name(format!(
            "full-profile-{}.json",
            key.trim_start_matches("sha256:")
        ));
        let launches = Arc::new(AtomicUsize::new(0));
        let fail = Arc::new(AtomicUsize::new(usize::MAX));
        let full_dir = Arc::new(Mutex::new(PathBuf::new()));
        let pause = Arc::new(tokio::sync::Semaphore::new(1));
        let launch: RouterLaunch = {
            let gate = pause.clone();
            let full_dir = full_dir.clone();
            let (count, failure) = (launches.clone(), fail.clone());
            Arc::new(move |config| {
                let index = count.fetch_add(1, Ordering::SeqCst);
                let runtime = private(runtimes.join(format!("router {index}")));
                let fails = failure.load(Ordering::SeqCst) == index;
                if config.allow_partial_offload {
                    *full_dir.lock().unwrap() = config.working_directory.clone();
                    assert_eq!(u64::from(config.context_tokens), FULL_CONTEXT_TOKENS);
                    assert_eq!(config.output_tokens, FULL_CONTEXT_OUTPUT);
                    assert_eq!(config.kv_cache, crate::capacity::elastic::KvCache::Q8);
                } else {
                    assert_eq!(config.context_tokens, context_tokens.unwrap_or(32_768));
                    assert_eq!(config.output_tokens, 2048);
                    assert_eq!(config.kv_cache, crate::capacity::elastic::KvCache::F16);
                }
                let gate = gate.clone();
                Box::pin(async move {
                    let _permit = gate.acquire().await.unwrap();
                    if fails {
                        launch_failing_router(config, runtime).await
                    } else {
                        launch_fixture_router(config, runtime).await
                    }
                })
            })
        };
        let (controller, _) = EngineController::initialize(
            &paths,
            Some(EnginePlan::Llama(plan.with_launch(launch))),
            None,
        )
        .await
        .unwrap();
        let routes = controller.routes().unwrap();
        assert!(routes.offers_full_window(&model));
        Self {
            _root: root,
            paths,
            controller,
            routes,
            model,
            report,
            full_dir,
            launches,
            fail,
            pause,
        }
    }

    fn request(&self, full: bool) -> tokio::task::JoinHandle<Routing> {
        let routes = self.routes.clone();
        let model = self.model.clone();
        tokio::spawn(async move {
            routes
                .routing(
                    SessionId::new(),
                    None,
                    false,
                    &model,
                    full.then_some(FULL_CONTEXT_TOKENS),
                )
                .await
        })
    }

    async fn swap(&mut self) -> Result<SwapEnd> {
        bounded(async {
            while self.routes.swap_check() != SwapCheck::Due {
                tokio::task::yield_now().await;
            }
        })
        .await;
        self.controller.begin_swap();
        let result = bounded(self.controller.swap_inventory(&self.paths)).await;
        self.controller.ended_swap();
        result
    }

    async fn stop(mut self) {
        self.controller
            .command(&self.paths, EngineCommand::Stop { force: true })
            .await
            .unwrap();
        assert!(!self.routes.is_available());
    }
}

async fn ready(request: tokio::task::JoinHandle<Routing>, tokens: u64) -> Box<InferenceRoute> {
    let Routing::Ready(route) = bounded(request).await.unwrap() else {
        panic!("route refused")
    };
    assert_eq!(route.context_tokens, Some(tokens));
    assert_eq!(route.full_context, tokens == FULL_CONTEXT_TOKENS);
    route
}

#[tokio::test]
async fn one_full_window_drains_then_restores_the_normal_profile_in_order() {
    let mut fixture = Fixture::start().await;
    let before = capacity::read_applied(&fixture.paths.state)
        .unwrap()
        .unwrap();
    let first = ready(fixture.request(false), 32_768).await;
    let full = fixture.request(true);
    bounded(fixture.routes.wanted()).await;
    assert_eq!(fixture.routes.swap_check(), SwapCheck::Waiting);
    let next = fixture.request(false);
    tokio::task::yield_now().await;
    let last = fixture.request(true);
    drop(first);
    assert!(matches!(
        fixture.swap().await.unwrap(),
        SwapEnd::WindowChanged
    ));
    let long = ready(full, FULL_CONTEXT_TOKENS).await;
    let preset = fs::read_to_string(fixture.full_dir.lock().unwrap().join("models.ini")).unwrap();
    assert!(preset.ends_with(
        "flash-attn = on\nmmproj-offload = off\nbatch-size = 1920\nubatch-size = 640\n"
    ));
    assert_eq!(fixture.routes.local_activity(), (0, 1));
    assert_eq!(fixture.routes.capacity().capacity.limit, 32_768);
    let mut policy = quip_store::AgentPolicy::new(fixture.model.clone());
    fixture.routes.child_grants(&mut policy, None);
    assert!(matches!(
        policy.context_grants,
        Some(quip_store::ContextGrantTable::Ready { full: 32_768, .. })
    ));
    assert_eq!(
        capacity::read_applied(&fixture.paths.state).unwrap(),
        Some(before)
    );
    assert!(!next.is_finished() && !last.is_finished());
    assert_eq!(fixture.routes.swap_check(), SwapCheck::Waiting);
    drop(long);
    fixture.swap().await.unwrap();
    let ordinary = ready(next, 32_768).await;
    assert_eq!(fixture.launches.load(Ordering::SeqCst), 3);
    last.abort();
    assert!(matches!(last.await, Err(error) if error.is_cancelled()));
    drop(ordinary);
    assert_eq!(fixture.routes.swap_check(), SwapCheck::None);
    fixture.stop().await;
}

#[tokio::test]
async fn a_manual_1m_ceiling_without_a_measurement_still_uses_the_tested_profile() {
    let mut fixture = Fixture::start_with_context(Some(1_048_576)).await;
    let current = fixture.routes.capacity();
    assert_eq!(current.capacity.limit, FULL_CONTEXT_TOKENS);
    assert!(current.capacity.measured.is_none());
    let full = fixture.request(true);
    fixture.swap().await.unwrap();
    let long = ready(full, FULL_CONTEXT_TOKENS).await;
    assert!(fixture.routes.temporary_window());
    let removal = fixture.routes.removal_guard(&fixture.model);
    assert_eq!(removal.unwrap_err().code, ErrorCode::Busy);
    drop(long);
    assert!(fixture.routes.removal_guard(&fixture.model).is_ok());
    fixture.swap().await.unwrap();
    assert!(!fixture.routes.temporary_window());
    assert_eq!(fixture.launches.load(Ordering::SeqCst), 3);
    fixture.stop().await;
}

#[tokio::test]
async fn cancellation_or_an_expired_report_leaves_the_running_router_alone() {
    let mut fixture = Fixture::start().await;
    let cancelled = fixture.request(true);
    bounded(fixture.routes.wanted()).await;
    let removal = fixture.routes.removal_guard(&fixture.model);
    assert_eq!(removal.unwrap_err().code, ErrorCode::Busy);
    cancelled.abort();
    assert!(cancelled.await.is_err());
    assert_eq!(fixture.routes.swap_check(), SwapCheck::None);
    assert!(fixture.routes.removal_guard(&fixture.model).is_ok());
    let stale = fixture.request(true);
    fs::remove_file(&fixture.report).unwrap();
    assert!(matches!(fixture.swap().await.unwrap(), SwapEnd::Unchanged));
    assert!(matches!(bounded(stale).await.unwrap(), Routing::Blocked(_)));
    assert!(!fixture.routes.offers_full_window(&fixture.model));
    assert!(matches!(
        bounded(fixture.request(true)).await.unwrap(),
        Routing::Blocked(detail) if detail.contains("quip probe --full-context")
    ));
    assert_eq!(fixture.routes.swap_check(), SwapCheck::None);
    assert_eq!(fixture.routes.local_activity(), (0, 0));
    drop(ready(fixture.request(false), 32_768).await);
    assert_eq!(fixture.launches.load(Ordering::SeqCst), 1);
    fixture.stop().await;
}

#[tokio::test]
async fn failed_full_window_launch_reopens_the_ordinary_queue() {
    let mut fixture = Fixture::start().await;
    fixture.fail.store(1, Ordering::SeqCst);
    let full = fixture.request(true);
    bounded(fixture.routes.wanted()).await;
    let next = fixture.request(false);
    assert!(matches!(fixture.swap().await.unwrap(), SwapEnd::Reverted));
    assert!(matches!(bounded(full).await.unwrap(), Routing::Blocked(_)));
    drop(ready(next, 32_768).await);
    assert_eq!(fixture.launches.load(Ordering::SeqCst), 3);
    fixture.stop().await;
}

#[tokio::test]
async fn failed_restoration_wakes_waiters_without_an_endpoint() {
    let mut fixture = Fixture::start().await;
    fixture.fail.store(2, Ordering::SeqCst);
    let full = fixture.request(true);
    fixture.swap().await.unwrap();
    let long = ready(full, FULL_CONTEXT_TOKENS).await;
    let next = fixture.request(false);
    bounded(fixture.routes.wanted()).await;
    drop(long);
    assert!(fixture.swap().await.is_err());
    assert!(matches!(bounded(next).await.unwrap(), Routing::Blocked(_)));
    assert!(!fixture.routes.is_available());
    fixture.stop().await;
}

#[tokio::test]
async fn a_probe_waiting_for_idle_defers_when_a_chat_needs_the_controller() {
    let mut fixture = Fixture::start().await;
    fixture.routes.set_owners(1);
    let request = CapacityProbeRequest {
        start: CapacityStart::Idle,
        ..Default::default()
    };
    let script = super::super::probe::ProbeScript::new(None);
    fixture.controller.script_probes(script);
    let routes = fixture.routes.clone();
    let model = fixture.model.clone();
    let Ok((_handle, transition)) = fixture
        .controller
        .begin_probe(&fixture.paths, request)
        .await
    else {
        panic!("the controller refused the probe");
    };
    let full = tokio::spawn(async move {
        routes
            .routing(
                SessionId::new(),
                None,
                false,
                &model,
                Some(FULL_CONTEXT_TOKENS),
            )
            .await
    });
    bounded(fixture.routes.wanted()).await;
    let (controller, end) = bounded(transition).await;
    fixture.controller = controller;
    fixture.controller.ended_probe(&end);
    assert_eq!(end.run.phase, CapacityPhase::Deferred);
    assert!(!fixture.routes.dispatch_closed());
    assert_eq!(fixture.launches.load(Ordering::SeqCst), 1);
    fixture.swap().await.unwrap();
    drop(ready(full, FULL_CONTEXT_TOKENS).await);
    fixture.routes.set_owners(0);
    fixture.swap().await.unwrap();
    fixture.stop().await;
}

#[tokio::test]
async fn unexpected_temporary_exit_restores_the_regular_router_before_waking_the_queue() {
    let mut fixture = Fixture::start().await;
    let full = fixture.request(true);
    fixture.swap().await.unwrap();
    let long = ready(full, FULL_CONTEXT_TOKENS).await;
    let next = fixture.request(false);
    bounded(fixture.routes.wanted()).await;
    fixture
        .controller
        .process()
        .unwrap()
        .force_stop()
        .await
        .unwrap();
    fixture.controller.exited();
    assert!(long.revoked.is_cancelled());
    assert!(!next.is_finished());
    drop(long);
    fixture.swap().await.unwrap();
    drop(ready(next, 32_768).await);
    assert_eq!(fixture.launches.load(Ordering::SeqCst), 3);
    fixture.stop().await;
}

#[tokio::test]
async fn cancelling_during_full_launch_releases_the_unclaimed_route() {
    let mut fixture = Fixture::start().await;
    let full = fixture.request(true);
    let launches = fixture.launches.clone();
    let cancel = async move {
        bounded(async {
            while launches.load(Ordering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await;
        full.abort();
        assert!(matches!(full.await, Err(error) if error.is_cancelled()));
    };
    let (result, ()) = tokio::join!(fixture.swap(), cancel);
    assert!(matches!(result.unwrap(), SwapEnd::WindowChanged));
    assert_eq!(fixture.routes.local_activity(), (0, 0));
    fixture.swap().await.unwrap();
    drop(ready(fixture.request(false), 32_768).await);
    fixture.stop().await;
}

#[tokio::test]
async fn a_stuck_temporary_worker_cannot_block_the_queue_after_its_lease_ends() {
    for status in ["loading", "invalid"] {
        let mut fixture = Fixture::start().await;
        let full = fixture.request(true);
        fixture.swap().await.unwrap();
        let long = ready(full, FULL_CONTEXT_TOKENS).await;
        let next = fixture.request(false);
        bounded(fixture.routes.wanted()).await;
        fs::write(fixture.full_dir.lock().unwrap().join("model-state"), status).unwrap();
        assert_eq!(fixture.routes.swap_check(), SwapCheck::Waiting);
        drop(long);
        assert!(matches!(fixture.swap().await.unwrap(), SwapEnd::Deferred));
        assert!(!next.is_finished());
        *fixture.routes.windows.restore_by.lock().unwrap() = Some(Instant::now());
        *fixture.routes.windows.retry.lock().unwrap() = None;
        assert!(matches!(
            fixture.swap().await.unwrap(),
            SwapEnd::WindowChanged
        ));
        drop(ready(next, 32_768).await);
        assert_eq!(fixture.launches.load(Ordering::SeqCst), 3);
        fixture.stop().await;
    }
}

#[tokio::test]
async fn pending_window_requests_count_for_status_and_stop_but_do_not_prevent_a_swap() {
    let mut fixture = Fixture::start().await;
    let full = fixture.request(true);
    bounded(fixture.routes.wanted()).await;
    let next = fixture.request(false);
    bounded(async {
        while fixture.routes.requested_activity() != (0, 2) {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let status = fixture
        .controller
        .command(&fixture.paths, EngineCommand::Status)
        .await
        .unwrap();
    assert_eq!(status.activity.unwrap().queued_requests, 2);
    let error = fixture
        .controller
        .command(&fixture.paths, EngineCommand::Stop { force: false })
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Busy);
    next.abort();
    assert!(next.await.is_err());
    assert_eq!(fixture.routes.requested_activity(), (0, 1));
    fixture.swap().await.unwrap();
    drop(ready(full, FULL_CONTEXT_TOKENS).await);
    fixture.swap().await.unwrap();
    assert_eq!(fixture.routes.requested_activity(), (0, 0));
    fixture.stop().await;
}

#[tokio::test]
async fn refusing_a_stop_during_launch_or_restore_keeps_both_chats() {
    let mut fixture = Fixture::start().await;
    let routes = fixture.routes.clone();
    let full = fixture.request(true);
    bounded(routes.wanted()).await;
    let normal = fixture.request(false);
    bounded(async {
        while routes.requested_activity() != (0, 2) {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let count = fixture.launches.clone();
    let pause = fixture.pause.clone();
    let mut full = Some(full);
    for generation in [2, 3] {
        let hold = pause.acquire().await.unwrap();
        let try_stop = async {
            bounded(async {
                while count.load(Ordering::SeqCst) < generation {
                    tokio::task::yield_now().await;
                }
            })
            .await;
            assert!(routes.windows.switching.load(Ordering::Acquire));
            let error = crate::server::hold_engine_stop(false, Some(&routes), None).unwrap_err();
            assert_eq!(error.code, ErrorCode::Busy);
            assert!(!routes.swap_stop_requested());
            drop(hold);
        };
        let (result, ()) = tokio::join!(fixture.swap(), try_stop);
        assert!(matches!(result.unwrap(), SwapEnd::WindowChanged));
        if let Some(request) = full.take() {
            let long = ready(request, FULL_CONTEXT_TOKENS).await;
            assert!(!normal.is_finished());
            drop(long);
        }
    }
    drop(ready(normal, 32_768).await);
    assert_eq!(routes.requested_activity(), (0, 0));
    fixture.stop().await;
}
