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
        llama::tests::linux::{
            launch_failing_router, launch_fixture_inventory, launch_fixture_router,
        },
    },
    settings::ManagedLlamaSettings,
};
use std::{fs, os::unix::fs::DirBuilderExt, path::PathBuf, sync::atomic::AtomicUsize};

// The fixture uses the default weights and either one or two 24 GiB cards.
// Keep explicit expectations for ordinary admission across a switch and rollback.
const SINGLE_CONTEXT: u64 = 131_072;
const SPLIT_CONTEXT: u64 = 262_144;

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
        Self::start_on(context_tokens, false).await
    }

    async fn start_on(context_tokens: Option<u32>, dual: bool) -> Self {
        Self::initialize(context_tokens, dual, None).await
    }

    async fn initialize(
        context_tokens: Option<u32>,
        dual: bool,
        recovery_fails: Option<bool>,
    ) -> Self {
        let root = tempfile::tempdir().unwrap();
        let state = private(root.path().join("state"));
        let config = private(root.path().join("config"));
        let runtimes = private(root.path().join("routers"));
        let (plan, settings) = ManagedLlamaPlan::fixture(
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
        let gpu = |id| device(id, "NVIDIA GeForce RTX 4090", "8.9", 24_564, "595.91.07");
        let mut devices = vec![gpu(FIRST)];
        let plan = if dual {
            use crate::capacity::host::{GpuChoice, gpu::tests::SECOND};
            use crate::engine::linux_managed::GpuChoiceReader;
            devices.push(gpu(SECOND));
            let store = crate::settings::SettingsStore::open(&paths.config).unwrap();
            store.initialize(settings).unwrap();
            let stamp = store.load().unwrap().stamp;
            store
                .set(&stamp, "capacity.gpus", Some(&format!("[\"{FIRST}\"]")))
                .unwrap();
            plan.with_gpu_choice(GpuChoiceReader::new(Some(store), GpuChoice::All))
        } else {
            plan
        };
        let plan = plan.with_inventory(Arc::new(FakeGpus {
            devices,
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
                rows: None,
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
            Arc::new(move |config, others, stores| {
                let index = count.fetch_add(1, Ordering::SeqCst);
                let runtime = private(runtimes.join(format!("router {index}")));
                let fail = failure.load(Ordering::SeqCst);
                // Zero is the initial launch, which already succeeded
                // before a test can ask every replacement to fail.
                let fails = fail == index || fail == 0;
                if config.allow_partial_offload {
                    *full_dir.lock().unwrap() = config.working_directory.clone();
                    assert_eq!(u64::from(config.context_tokens), FULL_CONTEXT_TOKENS);
                    assert_eq!(config.output_tokens, FULL_CONTEXT_OUTPUT);
                    assert_eq!(config.kv_cache, crate::capacity::elastic::KvCache::Q8);
                } else {
                    let cards = config.gpu_reading.as_ref().unwrap().selection.launched();
                    let automatic = match cards.len() {
                        1 => SINGLE_CONTEXT,
                        2 => SPLIT_CONTEXT,
                        _ => panic!("expected one or two fixture GPUs"),
                    };
                    assert_eq!(
                        u64::from(config.context_tokens),
                        context_tokens.map_or(automatic, u64::from)
                    );
                    assert_eq!(config.output_tokens, 2048);
                    assert_eq!(config.kv_cache, crate::capacity::elastic::KvCache::F16);
                }
                let gate = gate.clone();
                Box::pin(async move {
                    let _permit = gate.acquire().await.unwrap();
                    if fails {
                        launch_failing_router(config, runtime).await
                    } else if !others.is_empty()
                        || config
                            .gpu_reading
                            .as_ref()
                            .is_some_and(|reading| reading.selection.launched().len() > 1)
                    {
                        // Keep the selected split and its GPU identity on the fixture router.
                        launch_fixture_inventory(config, others, stores, runtime).await
                    } else {
                        launch_fixture_router(config, runtime).await
                    }
                })
            })
        };
        if let Some(fails) = recovery_fails {
            simulate_previous_boot(&state);
            if fails {
                fail.store(0, Ordering::SeqCst);
            }
        }
        let (controller, _) = EngineController::initialize(
            &paths,
            Some(EnginePlan::Llama(plan.with_launch(launch))),
            None,
        )
        .await
        .unwrap();
        let routes = controller.routes().unwrap();
        if recovery_fails != Some(true) {
            assert!(routes.offers_full_window(&model));
        }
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
        self.request_run(full, None)
    }

    fn request_run(&self, full: bool, run: Option<RunId>) -> tokio::task::JoinHandle<Routing> {
        let routes = self.routes.clone();
        let model = self.model.clone();
        tokio::spawn(async move {
            routes
                .routing(
                    SessionId::new(),
                    run,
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
    let route = match bounded(request).await.unwrap() {
        Routing::Ready(route) => route,
        Routing::Blocked(reason) => panic!("route refused: {reason}"),
    };
    assert_eq!(route.context_tokens, Some(tokens));
    assert_eq!(route.full_context, tokens == FULL_CONTEXT_TOKENS);
    route
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_small_request_waiting_for_the_split_rechecks_at_the_end_of_the_cooldown() {
    let mut fixture = Fixture::start_on(None, true).await;
    // This fixture initially pins the first device, even with two present.
    fixture.choose(None).await;
    assert!(matches!(
        fixture.swap().await.unwrap(),
        SwapEnd::GpusChanged
    ));
    let routes = &fixture.routes;
    let session = SessionId::new();
    let until = Instant::now() + Duration::from_secs(1);
    *routes.windows.backoff.lock().unwrap() = Some(until);
    let route =
        bounded(routes.route_model(session, None, false, &fixture.model, Some(SINGLE_CONTEXT)))
            .await
            .unwrap();
    assert_eq!(route.context_limit, Some(SPLIT_CONTEXT));
    let ticket = bounded(route.gate.as_ref().unwrap().reroute()).await;
    assert!(Instant::now() >= until);
    assert!(!route.revoked.is_cancelled());
    assert!(routes.gpus.ticket((session, None)).is_some());
    assert_eq!(fixture.launches.load(Ordering::SeqCst), 2);
    drop(route);
    drop(ticket);
    fixture.stop().await;
}

#[tokio::test]
async fn one_full_window_drains_then_restores_the_normal_profile_in_order() {
    let mut fixture = Fixture::start().await;
    let before = capacity::read_applied(&fixture.paths.state)
        .unwrap()
        .unwrap();
    let first = ready(fixture.request(false), SINGLE_CONTEXT).await;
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
    assert_eq!(fixture.routes.capacity().capacity.limit, SINGLE_CONTEXT);
    let mut policy = quip_store::AgentPolicy::new(fixture.model.clone());
    fixture
        .routes
        .child_grants(&mut policy, None, &fixture.routes.capacity().choices);
    assert!(matches!(
        policy.context_grants,
        Some(quip_store::ContextGrantTable::Ready {
            full: SINGLE_CONTEXT,
            ..
        })
    ));
    assert_eq!(
        capacity::read_applied(&fixture.paths.state).unwrap(),
        Some(before)
    );
    assert!(!next.is_finished() && !last.is_finished());
    assert_eq!(fixture.routes.swap_check(), SwapCheck::Waiting);
    drop(long);
    fixture.swap().await.unwrap();
    let ordinary = ready(next, SINGLE_CONTEXT).await;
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
    drop(ready(fixture.request(false), SINGLE_CONTEXT).await);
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
    drop(ready(next, SINGLE_CONTEXT).await);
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
    drop(ready(next, SINGLE_CONTEXT).await);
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
    drop(ready(fixture.request(false), SINGLE_CONTEXT).await);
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
        drop(ready(next, SINGLE_CONTEXT).await);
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
        while fixture.routes.requested_activity().0 != (0, 2) {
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
    assert_eq!(fixture.routes.requested_activity().0, (0, 1));
    fixture.swap().await.unwrap();
    drop(ready(full, FULL_CONTEXT_TOKENS).await);
    fixture.swap().await.unwrap();
    assert_eq!(fixture.routes.requested_activity().0, (0, 0));
    fixture.stop().await;
}

#[tokio::test]
async fn a_stop_during_the_private_window_launch_does_not_publish_the_worker() {
    let mut fixture = Fixture::start().await;
    let routes = fixture.routes.clone();
    let before = capacity::read_applied(&fixture.paths.state).unwrap();
    let full = fixture.request(true);
    bounded(routes.wanted()).await;
    let normal = fixture.request(false);
    let count = fixture.launches.clone();
    let pause = fixture.pause.clone();
    let hold = pause.acquire().await.unwrap();
    let interrupt = async {
        while count.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
        // The transition keeps admission open for queued requests while
        // the retiring worker is gone and the private one is unpublished.
        assert!(routes.windows.switching.load(Ordering::Acquire));
        assert!(routes.current.lock().unwrap().is_none());
        assert!(crate::server::hold_engine_stop(true, Some(&routes), None).unwrap());
        drop(hold);
    };
    let (result, ()) = tokio::join!(fixture.swap(), bounded(interrupt));
    assert!(matches!(result.unwrap(), SwapEnd::Stopped));
    assert!(!routes.is_available());
    assert!(!fixture.controller.has_process());
    assert!(fixture.controller.needs_relaunch());
    assert_eq!(
        capacity::read_applied(&fixture.paths.state).unwrap(),
        before
    );
    for request in [full, normal] {
        assert!(matches!(
            bounded(request).await.unwrap(),
            Routing::Blocked(_)
        ));
    }
    assert_eq!(routes.requested_activity(), ((0, 0), Vec::new()));
    fixture.stop().await;
}

#[tokio::test]
async fn refusing_a_stop_during_launch_or_restore_keeps_both_chats() {
    let mut fixture = Fixture::start().await;
    let routes = fixture.routes.clone();
    let full = fixture.request(true);
    bounded(routes.wanted()).await;
    let run = RunId::new();
    let normal = fixture.request_run(false, Some(run));
    bounded(async {
        while routes.requested_activity().0 != (0, 2) {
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
            assert!(routes.switching_gpu_status().is_none());
            let monitor = routes.switching_monitor_status().unwrap();
            assert_eq!(monitor.backend, EngineBackend::LlamaCpp);
            assert!(monitor.next_gpus.is_none() && monitor.gpus.is_empty());
            assert!(monitor.process_id.is_none() && monitor.pool.is_none());
            assert_eq!(
                monitor.assignments,
                [EngineAssignment {
                    run,
                    admitted: false,
                    slot: None,
                    reserved_tokens: None,
                }]
            );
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
    drop(ready(normal, SINGLE_CONTEXT).await);
    assert_eq!(routes.requested_activity().0, (0, 0));
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
impl Fixture {
    async fn install_other(&self) {
        let model = "qwen4-standard";
        let config = &self.paths.config;
        let store = crate::settings::SettingsStore::open(config).unwrap();
        let dir = store
            .load()
            .unwrap()
            .settings
            .model_storage
            .destination(config, model)
            .unwrap();
        crate::engine::llama_weights::sparse_verified_fixture(config, model, &dir);
        self.controller.refresh_inventory(&self.paths).await;
    }

    fn save_choice(&self, uuid: Option<&str>) {
        let store = crate::settings::SettingsStore::open(&self.paths.config).unwrap();
        let stamp = store.load().unwrap().stamp;
        let choice = uuid.map(|uuid| format!("[\"{uuid}\"]"));
        store
            .set(&stamp, "capacity.gpus", choice.as_deref())
            .unwrap();
    }

    fn set_second_budget(&self, percent: u8) {
        use crate::capacity::host::gpu::tests::SECOND;
        let store = crate::settings::SettingsStore::open(&self.paths.config).unwrap();
        let stamp = store.load().unwrap().stamp;
        let edit = format!(r#"{{ "{FIRST}" = 100, "{SECOND}" = {percent} }}"#);
        store.set(&stamp, "capacity.gpus", Some(&edit)).unwrap();
    }

    fn lower_budget(&self) {
        // Keep the fixture's original context. A 60% budget cannot fit
        // this model on one card. The test isolates the generation switch.
        let store = crate::settings::SettingsStore::open(&self.paths.config).unwrap();
        let stamp = store.load().unwrap().stamp;
        let edits = format!(r#"{{ "{FIRST}" = 95 }}"#);
        store.set(&stamp, "capacity.gpus", Some(&edits)).unwrap();
    }

    async fn choose(&self, uuid: Option<&str>) {
        self.save_choice(uuid);
        // An interval's first tick is immediate, then the watcher waits
        // for its retained inventory task.
        let mut watch = self.controller.gpu_watch().unwrap();
        bounded(watch.changed()).await;
        bounded(watch.changed()).await;
    }

    async fn status(&mut self) -> EngineStatus {
        self.controller
            .command(&self.paths, EngineCommand::Status)
            .await
            .unwrap()
    }

    async fn rerouting(&self, owner: SessionId) -> Box<dyn Send> {
        let selected = self
            .routes
            .route_model(owner, None, false, &self.model, None)
            .await
            .unwrap();
        self.choose(None).await;
        self.routes.gpus.release_waiters();
        bounded(selected.gate.as_ref().unwrap().reroute()).await
    }
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_stop_during_a_gpu_launch_or_rollback_never_publishes_the_router() {
    use crate::engine::{ProbeStop, transitions};

    for (rollback, prepare) in [(false, false), (true, false), (false, true)] {
        let mut fixture = Fixture::start_on(None, true).await;
        if rollback {
            fixture.fail.store(1, Ordering::SeqCst);
        }
        fixture.choose(None).await;
        let routes = fixture.routes.clone();
        let model = fixture.model.clone();
        let launches = fixture.launches.clone();
        let pause = fixture.pause.clone();
        let hold = pause.acquire().await.unwrap();
        assert!(routes.switching_gpu_status().is_none());
        let interrupt = async {
            while launches.load(Ordering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }
            let status = routes.switching_gpu_status().expect("switch in progress");
            assert!(status.process_id.is_none() && status.gpus.is_empty());
            assert!(status.gpu_wait.is_none() && status.activity.is_none());
            let pending = status.next_gpus.unwrap();
            assert_eq!(pending.gpus.len(), 2);
            assert_eq!(pending.waiting_for, NextGpus::SWITCHING);
            let hold = if rollback {
                // Let the failed target take its turn. Queue this pause
                // ahead of the rollback on the same FIFO semaphore.
                drop(hold);
                let next = pause.acquire().await.unwrap();
                while launches.load(Ordering::SeqCst) < 3 {
                    tokio::task::yield_now().await;
                }
                let recovery = routes.switching_gpu_status().unwrap().next_gpus.unwrap();
                assert_eq!(recovery.gpus, routes.gpus.ordinary().unwrap().labels);
                assert_eq!(recovery.gpus.len(), 1);
                next
            } else {
                hold
            };
            let run = RunId::new();
            let queue = routes.clone();
            let waiting = tokio::spawn(async move {
                queue
                    .routing(SessionId::new(), Some(run), false, &model, None)
                    .await
            });
            while routes.windows.waiters() == 0 {
                tokio::task::yield_now().await;
            }
            let switching = routes.switching_gpu_status().unwrap();
            assert!(switching.gpus.is_empty() && switching.process_id.is_none());
            assert_eq!(
                switching.assignments,
                [EngineAssignment {
                    run,
                    admitted: false,
                    slot: None,
                    reserved_tokens: None,
                }]
            );
            if prepare {
                assert!(transitions::preempt(None, Some(&routes), ProbeStop::Daemon).is_some());
            } else {
                assert!(crate::server::hold_engine_stop(true, Some(&routes), None).unwrap());
            }
            drop(hold);
            waiting.await.unwrap()
        };
        let (result, waiting) = tokio::join!(fixture.swap(), bounded(interrupt));
        assert!(matches!(result.unwrap(), SwapEnd::Stopped));
        assert!(matches!(waiting, Routing::Blocked(_)));
        assert!(!routes.is_available());
        assert!(!fixture.controller.has_process());
        if prepare {
            // An aborted prepare reopens admission and starts production once.
            assert!(fixture.controller.needs_relaunch());
            let status = fixture
                .controller
                .relaunch_after_probe(&fixture.paths)
                .await
                .unwrap();
            assert_eq!(status.gpus.len(), 2);
            assert!(!fixture.controller.needs_relaunch());
            drop(ready(fixture.request(false), SPLIT_CONTEXT).await);
        }
        fixture.stop().await;
    }
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_queued_full_window_does_not_advertise_a_cancelled_gpu_switch() {
    let mut fixture = Fixture::start_on(None, true).await;
    let routes = fixture.routes.clone();
    let first = fixture.status().await.gpus;
    let full = fixture.request(true);
    bounded(routes.wanted()).await;
    fixture.choose(None).await;
    assert_eq!(routes.swap_check(), SwapCheck::Due);
    fixture.controller.begin_swap();
    let target = routes.switching_gpu_status().unwrap().next_gpus.unwrap();
    assert_eq!(target.gpus.len(), 2);

    // The watcher can run between scheduling the swap and its first poll.
    fixture.save_choice(Some(FIRST));
    let mut watch = fixture.controller.gpu_watch().unwrap();
    bounded(watch.changed()).await;
    assert!(!routes.gpus.pending());
    let hold = fixture.pause.acquire().await.unwrap();
    let inspect = async {
        while fixture.launches.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
        assert!(routes.switching_gpu_status().is_none());
        drop(hold);
    };
    let swap = fixture.controller.swap_inventory(&fixture.paths);
    let (result, ()) = tokio::join!(bounded(swap), bounded(inspect));
    fixture.controller.ended_swap();
    assert!(matches!(result.unwrap(), SwapEnd::WindowChanged));
    drop(ready(full, FULL_CONTEXT_TOKENS).await);
    fixture.swap().await.unwrap();
    assert_eq!(fixture.status().await.gpus, first);
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_later_save_does_not_relabel_an_in_flight_gpu_launch() {
    let mut fixture = Fixture::start_on(None, true).await;
    fixture.choose(None).await;
    let store = crate::settings::SettingsStore::open(&fixture.paths.config).unwrap();
    let mut watch = fixture.controller.gpu_watch().unwrap();
    let routes = fixture.routes.clone();
    let launches = fixture.launches.clone();
    let pause = fixture.pause.clone();
    let hold = pause.acquire().await.unwrap();
    let save = async {
        while launches.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
        let target = routes.switching_gpu_status().unwrap().next_gpus.unwrap();
        assert_eq!(target.gpus.len(), 2);
        let stamp = store.load().unwrap().stamp;
        store
            .set(&stamp, "capacity.gpus", Some(&format!("[\"{FIRST}\"]")))
            .unwrap();
        watch.changed().await;
        assert!(!routes.gpus.pending());
        let active = routes.switching_gpu_status().unwrap().next_gpus.unwrap();
        assert_eq!(active.gpus, target.gpus);
        drop(hold);
    };
    let (result, ()) = tokio::join!(fixture.swap(), bounded(save));
    assert!(matches!(result.unwrap(), SwapEnd::GpusChanged));
    assert!(routes.switching_gpu_status().is_none());
    assert_eq!(fixture.status().await.gpus.len(), 2);
    fixture.stop().await;
}

fn surviving_worker(pid: u32) -> tokio::process::Child {
    // A child in the same process group outlives the router, as a GPU
    // worker stuck in the driver can. Keep it under the test's control.
    tokio::process::Command::new("/bin/cat")
        .env_clear()
        .process_group(i32::try_from(pid).unwrap())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

#[tokio::test]
async fn a_planned_window_switch_waits_for_the_previous_workers() {
    let mut fixture = Fixture::start().await;
    let mut worker = surviving_worker(fixture.controller.monitor().process_id.unwrap());
    let input = worker.stdin.take().unwrap();
    let full = fixture.request(true);
    let error = fixture.swap().await.unwrap_err();
    assert!(error.to_string().contains("could not confirm"), "{error}");
    assert_eq!(fixture.launches.load(Ordering::SeqCst), 1);
    assert!(!fixture.routes.is_available());
    assert!(matches!(bounded(full).await.unwrap(), Routing::Blocked(_)));
    assert!(worker.try_wait().unwrap().is_none());
    drop(input);
    assert!(bounded(worker.wait()).await.unwrap().success());
    fixture.stop().await;
}

#[tokio::test]
async fn an_unexpected_router_exit_cannot_restore_a_window_over_a_surviving_worker() {
    let mut fixture = Fixture::start().await;
    let full = fixture.request(true);
    fixture.swap().await.unwrap();
    let long = ready(full, FULL_CONTEXT_TOKENS).await;
    let mut worker = surviving_worker(fixture.controller.monitor().process_id.unwrap());
    let input = worker.stdin.take().unwrap();
    let router = fixture.controller.process().unwrap();
    router.force_stop().await.unwrap();
    bounded(router.wait_for_exit()).await.unwrap();
    fixture.controller.exited();
    assert!(long.revoked.is_cancelled());
    drop(long);
    assert!(!fixture.controller.has_process());
    let error = fixture.swap().await.unwrap_err();
    assert!(error.to_string().contains("could not confirm"));
    assert!(!fixture.routes.is_available());
    let restart = fixture
        .controller
        .command(&fixture.paths, EngineCommand::Restart { force: true })
        .await
        .unwrap_err();
    assert_eq!(restart.code, ErrorCode::Busy);
    assert!(restart.message.contains("workers exited"));
    assert_eq!(fixture.launches.load(Ordering::SeqCst), 2);
    assert!(worker.try_wait().unwrap().is_none());
    drop(input);
    assert!(bounded(worker.wait()).await.unwrap().success());
    fixture.stop().await;
}

#[tokio::test]
async fn a_prior_boot_restart_attempt_leaves_the_daemon_available_even_if_the_router_fails() {
    for fails in [true, false] {
        let mut fixture = Fixture::initialize(None, false, Some(fails)).await;
        let paths = &fixture.paths;
        let status = fixture.controller.monitor();
        assert_eq!(fixture.launches.load(Ordering::SeqCst), 1);
        assert_eq!(status.inhibited, fails);
        assert_eq!(
            read_engine_intent(&paths.state).unwrap().is_inhibited(),
            fails
        );
        assert!(!paths.state.join("inference-restart-v1.json").exists());
        assert_eq!(fixture.routes.is_available(), !fails);
        if fails {
            fixture.fail.store(usize::MAX, Ordering::SeqCst);
            fixture
                .controller
                .command(paths, EngineCommand::Start)
                .await
                .unwrap();
            assert!(fixture.routes.is_available());
        }
        fixture.stop().await;
    }
}

#[tokio::test]
async fn a_stop_while_the_retired_worker_is_stuck_cancels_reboot_recovery() {
    let mut fixture = Fixture::start().await;
    let paths = &fixture.paths;
    let mut worker = surviving_worker(fixture.controller.monitor().process_id.unwrap());
    let input = worker.stdin.take().unwrap();
    let _ = bounded(
        fixture
            .controller
            .command(paths, EngineCommand::Restart { force: true }),
    )
    .await
    .unwrap_err();
    let marker = paths.state.join("inference-restart-v1.json");
    assert!(marker.exists());
    let error = bounded(
        fixture
            .controller
            .command(paths, EngineCommand::Stop { force: true }),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::Busy);
    assert!(!marker.exists());
    assert!(read_engine_intent(&paths.state).unwrap().is_inhibited());
    drop(input);
    assert!(bounded(worker.wait()).await.unwrap().success());
    fixture.stop().await;
}

#[tokio::test]
async fn a_reaped_router_does_not_let_a_restart_bypass_its_surviving_worker() {
    let mut fixture = Fixture::start().await;
    let paths = &fixture.paths;
    let mut worker = surviving_worker(fixture.controller.monitor().process_id.unwrap());
    let input = worker.stdin.take().unwrap();
    let restart = EngineCommand::Restart { force: true };
    let error = bounded(fixture.controller.command(paths, restart))
        .await
        .unwrap_err();
    assert!(error.message.contains("could not confirm"));
    // The server would immediately observe another exit on this handle
    // and call exited(), losing the outstanding checks.
    assert!(!fixture.controller.has_process());
    assert!(fixture.controller.monitor().inhibited);
    let recovery = paths.state.join("inference-restart-v1.json");
    assert!(recovery.exists());
    assert!(!fixture.routes.is_available());
    for command in [EngineCommand::Start, restart] {
        let error = bounded(fixture.controller.command(paths, command))
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Busy);
        assert!(error.message.contains("workers exited"));
    }
    let Err(refused) = fixture
        .controller
        .begin_probe(paths, Default::default())
        .await
    else {
        panic!("a probe could launch beside the surviving worker");
    };
    let (controller, error) = *refused;
    fixture.controller = controller;
    assert_eq!(error.code, ErrorCode::Busy);
    assert!(error.message.contains("workers exited"));
    assert_eq!(fixture.launches.load(Ordering::SeqCst), 1);
    assert!(worker.try_wait().unwrap().is_none());
    drop(input);
    assert!(bounded(worker.wait()).await.unwrap().success());
    let replacement = bounded(fixture.controller.command(paths, EngineCommand::Start))
        .await
        .unwrap();
    assert!(replacement.process_id.is_some() && !replacement.inhibited);
    assert!(!recovery.exists());
    assert_eq!(fixture.launches.load(Ordering::SeqCst), 2);
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn an_old_gpu_ticket_is_revoked_without_blocking_a_new_generation() {
    let mut fixture = Fixture::start_on(None, true).await;
    let session = SessionId::new();
    let ticket = fixture.rerouting(session).await;
    assert!(fixture.routes.stop_would_interrupt());
    fixture
        .controller
        .command(&fixture.paths, EngineCommand::Restart { force: true })
        .await
        .unwrap();
    assert!(!fixture.routes.stop_would_interrupt());
    drop(ready(fixture.request(false), SPLIT_CONTEXT).await);
    let retry = fixture
        .routes
        .routing(session, None, false, &fixture.model, None);
    assert!(matches!(bounded(retry).await, Routing::Blocked(_)));
    drop(ticket);
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_request_boundary_probe_preserves_gpu_tickets_after_a_switch_or_rollback() {
    for rollback in [false, true] {
        let mut fixture = Fixture::start_on(None, true).await;
        let session = SessionId::new();
        let ticket = fixture.rerouting(session).await;
        if rollback {
            fixture.fail.store(1, Ordering::SeqCst);
        }
        let end = fixture.swap().await.unwrap();
        if rollback {
            assert!(matches!(end, SwapEnd::Reverted));
        } else {
            assert!(matches!(end, SwapEnd::GpusChanged));
        }
        let routes = fixture.routes.clone();
        assert!(routes.gpus.has_tickets() && !routes.gpus.pending());
        routes.set_owners(2);
        let later = fixture.request(false);
        bounded(async {
            while routes.windows.waiters() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await;
        let before = fixture.status().await;
        assert!(before.process_id.is_some());
        let script = ProbeScript::new(None);
        script.release();
        fixture.controller.script_probes(script.clone());
        let request = CapacityProbeRequest {
            start: CapacityStart::RequestBoundary,
            ..Default::default()
        };
        let Ok((_handle, transition)) = fixture
            .controller
            .begin_probe(&fixture.paths, request)
            .await
        else {
            panic!("expected a request-boundary probe");
        };
        let (controller, end) = bounded(transition).await;
        fixture.controller = controller;
        fixture.controller.ended_probe(&end);
        assert_eq!(end.run.phase, CapacityPhase::Deferred);
        assert!(end.run.detail.as_deref().unwrap().contains("resuming"));
        assert!(script.trigger().is_none());
        assert_eq!(fixture.status().await.process_id, before.process_id);
        assert!(!routes.dispatch_closed());
        let resumed = bounded(routes.route_model(session, None, false, &fixture.model, None))
            .await
            .expect("the ticket survives the probe");
        assert!(!later.is_finished());
        drop((ticket, resumed));
        drop(
            ready(
                later,
                if rollback {
                    SINGLE_CONTEXT
                } else {
                    SPLIT_CONTEXT
                },
            )
            .await,
        );
        routes.set_owners(0);
        assert!(!routes.stop_would_interrupt());
        fixture.stop().await;
    }
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn unassigned_requests_keep_their_order_through_a_gpu_reroute_and_cancellation() {
    // Poll exactly once to control arrival order and later try to pass
    // earlier requests by polling the newest one first.
    async fn waiting(request: impl Future<Output = Routing>) {
        tokio::select! {
            biased;
            _ = request => panic!("request passed its predecessor"),
            () = std::future::ready(()) => {}
        }
    }

    for cancel in [false, true] {
        let mut fixture = Fixture::start_on(None, true).await;
        let owner = SessionId::new();
        let ticket = fixture.rerouting(owner).await;
        let routes = fixture.routes.clone();
        let model = fixture.model.clone();
        let request = |full: bool| {
            Box::pin(routes.routing(
                SessionId::new(),
                None,
                false,
                &model,
                full.then_some(FULL_CONTEXT_TOKENS),
            ))
        };
        let mut first = request(true);
        let mut middle = request(false);
        let mut last = request(false);
        waiting(first.as_mut()).await;
        waiting(middle.as_mut()).await;
        waiting(last.as_mut()).await;
        let mut middle = (!cancel).then_some(middle);
        assert!(matches!(
            fixture.swap().await.unwrap(),
            SwapEnd::GpusChanged
        ));
        let mut late = request(false);
        waiting(late.as_mut()).await;
        let resumed = bounded(routes.route_model(owner, None, false, &model, None))
            .await
            .unwrap();
        drop(ticket);
        drop(resumed);
        waiting(late.as_mut()).await;
        waiting(last.as_mut()).await;
        if let Some(middle) = &mut middle {
            waiting(middle.as_mut()).await;
        }
        // Only the original single GPU had a matching full trial.
        assert!(matches!(bounded(first).await, Routing::Blocked(reason) if reason.contains("1M")));
        if let Some(middle) = middle {
            waiting(last.as_mut()).await;
            assert!(matches!(bounded(middle).await, Routing::Ready(_)));
        }
        waiting(late.as_mut()).await;
        assert!(matches!(bounded(last).await, Routing::Ready(_)));
        assert!(matches!(bounded(late).await, Routing::Ready(_)));
        assert_eq!(routes.requested_activity().0, (0, 0));
        fixture.stop().await;
    }
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_saved_change_waits_for_idle_and_revalidates_the_next_full_request() {
    let mut fixture = Fixture::start_on(None, true).await;
    let before = fixture.status().await;
    assert_eq!(before.gpus.len(), 1);
    let busy = ready(fixture.request(false), SINGLE_CONTEXT).await;
    let long = fixture.request(true);
    bounded(fixture.routes.wanted()).await;
    fixture.choose(None).await;
    assert_eq!(fixture.routes.swap_check(), SwapCheck::Waiting);
    let status = fixture.status().await;
    assert_eq!(status.process_id, before.process_id);
    let pending = status.next_gpus.unwrap();
    assert_eq!(pending.gpus.len(), 2);
    assert!(pending.blocked.is_none());
    assert!(!fixture.routes.dispatch_closed());
    assert!(
        fixture
            .controller
            .command(&fixture.paths, EngineCommand::Stop { force: false })
            .await
            .is_err()
    );
    drop(busy);
    assert!(matches!(
        fixture.swap().await.unwrap(),
        SwapEnd::GpusChanged
    ));
    let status = fixture.status().await;
    assert_eq!(status.gpus, pending.gpus);
    assert!(status.next_gpus.is_none());
    assert!(status.gpu_switch_error.is_none());
    assert!(!fixture.routes.offers_full_window(&fixture.model));
    assert!(matches!(fixture.swap().await.unwrap(), SwapEnd::Unchanged));
    assert!(
        matches!(bounded(long).await.unwrap(), Routing::Blocked(message) if message.contains("1M"))
    );
    fixture.choose(Some(FIRST)).await;
    fixture.swap().await.unwrap();
    assert!(fixture.routes.offers_full_window(&fixture.model));
    assert_eq!(fixture.status().await.gpus, before.gpus);
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_gpu_edit_during_inventory_launch_waits_for_the_next_transition() {
    let mut fixture = Fixture::start_on(None, true).await;
    fixture.install_other().await;
    let before = fixture.status().await;
    let store = crate::settings::SettingsStore::open(&fixture.paths.config).unwrap();
    let mut watch = fixture.controller.gpu_watch().unwrap();
    let launches = fixture.launches.clone();
    let pause = fixture.pause.clone();
    let hold = pause.acquire().await.unwrap();
    let routes = fixture.routes.clone();
    assert!(routes.switching_monitor_status().is_none());
    let save = async {
        while launches.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
        // No GPU choice or context change is pending. An inventory-only
        // transition must still keep queued public runs visible.
        let run = RunId::new();
        let mut claim = routes.removals.claim("other-model");
        let queued = routes.windows.waiting(Some(run), &mut claim);
        assert!(routes.switching_gpu_status().is_none());
        let status = routes.switching_monitor_status().unwrap();
        assert!(status.next_gpus.is_none() && status.gpus.is_empty());
        assert_eq!(
            status.assignments,
            [EngineAssignment {
                run,
                admitted: false,
                slot: None,
                reserved_tokens: None,
            }]
        );
        drop((queued, claim));
        let stamp = store.load().unwrap().stamp;
        store.set(&stamp, "capacity.gpus", None).unwrap();
        watch.changed().await;
        watch.changed().await;
        drop(hold);
    };
    let (result, ()) = tokio::join!(fixture.swap(), bounded(save));
    assert!(matches!(result.unwrap(), SwapEnd::Swapped));
    let after = fixture.status().await;
    assert_eq!(after.gpus, before.gpus);
    assert_eq!(after.next_gpus.unwrap().gpus.len(), 2);
    assert_eq!(fixture.routes.gpu_check(), Some(SwapCheck::Due));
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn gpu_rollback_does_not_pick_up_a_new_installation() {
    let mut fixture = Fixture::start_on(None, true).await;
    let before = fixture.status().await;
    fixture.install_other().await;
    fixture.choose(None).await;
    fixture.fail.store(1, Ordering::SeqCst);
    assert!(matches!(fixture.swap().await.unwrap(), SwapEnd::Reverted));
    assert_eq!(fixture.status().await.gpus, before.gpus);
    assert!(!fixture.routes.capacity().serves("qwen4-standard"));
    assert_eq!(fixture.routes.swap_check(), SwapCheck::Due);
    assert!(matches!(fixture.swap().await.unwrap(), SwapEnd::Swapped));
    assert!(fixture.routes.capacity().serves("qwen4-standard"));
    assert!(fixture.status().await.next_gpus.unwrap().blocked.is_some());
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_blocked_gpu_switch_keeps_inventory_previews_on_the_running_cards() {
    let mut fixture = Fixture::start_on(None, true).await;
    // The saved two-card choice permits 256K, but the failed switch
    // restored the one-card generation with a 128K limit.
    fixture.choose(None).await;
    fixture.fail.store(1, Ordering::SeqCst);
    assert!(matches!(fixture.swap().await.unwrap(), SwapEnd::Reverted));
    assert!(fixture.status().await.next_gpus.unwrap().blocked.is_some());

    let request = fixture.request(true);
    fixture.swap().await.unwrap();
    let full = ready(request, FULL_CONTEXT_TOKENS).await;
    fixture.install_other().await;
    let routes = fixture.routes.clone();
    let preview = || {
        routes
            .local_models()
            .iter()
            .find(|model| model.id == "qwen4-standard")
            .unwrap()
            .context_tokens
    };
    assert_eq!(preview(), SINGLE_CONTEXT);
    drop(full);
    assert!(matches!(
        fixture.swap().await.unwrap(),
        SwapEnd::WindowChanged
    ));
    fixture.controller.refresh_inventory(&fixture.paths).await;
    assert!(!routes.capacity().serves("qwen4-standard"));
    assert_eq!(preview(), SINGLE_CONTEXT);
    assert!(matches!(fixture.swap().await.unwrap(), SwapEnd::Swapped));
    assert!(routes.capacity().serves("qwen4-standard"));
    assert_eq!(
        routes.capacity().of("qwen4-standard").0.limit,
        SINGLE_CONTEXT
    );
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn excluding_the_last_available_gpu_blocks_dispatch_and_inventory_until_corrected() {
    let mut fixture = Fixture::start_on(None, true).await;
    let before = fixture.status().await;
    fixture.install_other().await;
    fixture
        .choose(Some("GPU-0b3c56a1-0000-4000-8000-000000000000"))
        .await;
    let blocked = fixture.status().await.next_gpus.unwrap();
    assert!(blocked.blocked.is_some());
    assert_eq!(fixture.routes.swap_check(), SwapCheck::None);
    for full in [false, true] {
        assert!(matches!(bounded(fixture.request(full)).await.unwrap(),
            Routing::Blocked(message) if message.contains("saved GPU limits")));
    }
    assert!(!fixture.routes.offers_full_window(&fixture.model));
    assert_eq!(fixture.launches.load(Ordering::SeqCst), 1);
    fixture.save_choice(Some(FIRST));
    bounded(fixture.controller.gpu_watch().unwrap().changed()).await;
    assert_eq!(fixture.routes.swap_check(), SwapCheck::Due);
    fixture.fail.store(1, Ordering::SeqCst);
    assert!(matches!(fixture.swap().await.unwrap(), SwapEnd::Reverted));
    let restored = fixture.status().await;
    assert_eq!(restored.gpus, before.gpus);
    assert!(restored.next_gpus.is_none());
    assert!(!fixture.routes.capacity().serves("qwen4-standard"));
    fixture.routes.inventory().retry_at = None;
    assert!(matches!(fixture.swap().await.unwrap(), SwapEnd::Swapped));
    assert!(fixture.routes.capacity().serves("qwen4-standard"));
    let updated = fixture.status().await;
    assert_eq!(updated.gpus, before.gpus);
    assert!(updated.next_gpus.is_none());
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_failed_probe_restores_only_the_previously_served_models() {
    check_probe_with_pending_install(false).await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_successful_probe_keeps_a_pending_install_for_the_inventory_swap() {
    check_probe_with_pending_install(true).await;
}

#[cfg(target_arch = "x86_64")]
async fn check_probe_with_pending_install(success: bool) {
    let mut fixture = Fixture::start_on(None, true).await;
    fixture.install_other().await;
    let result = success.then_some(super::super::probe::script::ScriptedResult {
        context_tokens: SINGLE_CONTEXT,
        instances: 1,
    });
    let script = ProbeScript::new(result);
    script.release();
    fixture.controller.script_probes(script);
    let Ok((_handle, transition)) = fixture
        .controller
        .begin_probe(
            &fixture.paths,
            CapacityProbeRequest {
                start: CapacityStart::RequestBoundary,
                ..Default::default()
            },
        )
        .await
    else {
        panic!("the controller refused the probe");
    };
    let (controller, end) = bounded(transition).await;
    fixture.controller = controller;
    fixture.controller.ended_probe(&end);
    let expected = if success {
        CapacityPhase::Applied
    } else {
        CapacityPhase::Failed
    };
    assert_eq!(end.run.phase, expected, "{:?}", end.run);
    assert!(fixture.routes.is_available());
    assert!(!fixture.routes.capacity().serves("qwen4-standard"));
    assert_eq!(fixture.routes.swap_check(), SwapCheck::Due);
    assert!(matches!(fixture.swap().await.unwrap(), SwapEnd::Swapped));
    assert!(fixture.routes.capacity().serves("qwen4-standard"));
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn inventory_refresh_after_a_temporary_worker_exits_keeps_the_ordinary_models() {
    let mut fixture = Fixture::start_on(None, true).await;
    let request = fixture.request(true);
    fixture.swap().await.unwrap();
    let full = ready(request, FULL_CONTEXT_TOKENS).await;
    fixture
        .controller
        .process()
        .unwrap()
        .force_stop()
        .await
        .unwrap();
    fixture.controller.exited();
    drop(full);
    fixture.install_other().await;
    assert!(!fixture.routes.capacity().serves("qwen4-standard"));
    assert!(matches!(
        fixture.swap().await.unwrap(),
        SwapEnd::WindowChanged
    ));
    assert!(!fixture.routes.capacity().serves("qwen4-standard"));
    assert_eq!(fixture.routes.swap_check(), SwapCheck::Due);
    assert!(matches!(fixture.swap().await.unwrap(), SwapEnd::Swapped));
    assert!(fixture.routes.capacity().serves("qwen4-standard"));
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn restoring_a_full_window_leaves_new_models_for_the_next_inventory_swap() {
    let mut fixture = Fixture::start_on(None, true).await;
    let request = fixture.request(true);
    fixture.swap().await.unwrap();
    let full = ready(request, FULL_CONTEXT_TOKENS).await;
    fixture.install_other().await;
    drop(full);
    assert!(matches!(
        fixture.swap().await.unwrap(),
        SwapEnd::WindowChanged
    ));
    assert!(!fixture.routes.capacity().serves("qwen4-standard"));
    assert_eq!(fixture.routes.swap_check(), SwapCheck::Due);
    assert!(matches!(fixture.swap().await.unwrap(), SwapEnd::Swapped));
    assert!(fixture.routes.capacity().serves("qwen4-standard"));
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_switch_failure_rolls_back_once_and_holds_the_saved_choice() {
    let mut fixture = Fixture::start_on(None, true).await;
    let before = fixture.status().await;
    fixture.fail.store(1, Ordering::SeqCst);
    fixture.choose(None).await;
    assert!(matches!(fixture.swap().await.unwrap(), SwapEnd::Reverted));
    let restored = fixture.status().await;
    assert_eq!(restored.gpus, before.gpus);
    assert!(restored.gpu_switch_error.is_some());
    assert!(restored.next_gpus.unwrap().blocked.is_some());
    assert_eq!(fixture.routes.swap_check(), SwapCheck::None);
    assert_eq!(fixture.launches.load(Ordering::SeqCst), 3);
    assert!(fixture.routes.offers_full_window(&fixture.model));
    let mut watch = fixture.controller.gpu_watch().unwrap();
    bounded(watch.changed()).await;
    assert_eq!(fixture.routes.swap_check(), SwapCheck::None);
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_save_during_a_full_request_is_applied_only_after_release() {
    let mut fixture = Fixture::start_on(None, true).await;
    let request = fixture.request(true);
    fixture.swap().await.unwrap();
    let full = ready(request, FULL_CONTEXT_TOKENS).await;
    fixture.choose(None).await;
    assert_eq!(fixture.routes.swap_check(), SwapCheck::Waiting);
    assert_eq!(fixture.status().await.gpus.len(), 1);
    assert!(!full.revoked.is_cancelled());
    drop(full);
    fixture.swap().await.unwrap();
    let restored = fixture.status().await;
    assert_eq!(restored.gpus.len(), 2);
    assert!(restored.next_gpus.is_none());
    assert_eq!(fixture.launches.load(Ordering::SeqCst), 3);
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_gpu_waiter_releases_its_assignment_and_keeps_priority_over_the_window_queue() {
    let mut fixture = Fixture::start_on(None, true).await;
    let session = SessionId::new();
    let model = fixture.model.clone();
    let selected = fixture
        .routes
        .route_model(session, None, false, &model, None)
        .await
        .unwrap();
    let gate = selected.gate.as_ref().unwrap();
    let lease = gate.acquire().unwrap();
    let slot = selected.permit.acquire().await.unwrap();
    let next = fixture.request(true);
    bounded(fixture.routes.wanted()).await;
    fixture.routes.set_owners(3);
    fixture.choose(None).await;
    // The server sets this when the loader reports a GPU wait.
    fixture.routes.gpus.release_waiters();
    let ticket = bounded(gate.reroute()).await;
    drop((slot, lease));
    drop(selected);
    assert_eq!(fixture.routes.local_activity(), (0, 0));
    let routes = fixture.routes.clone();
    let retry =
        tokio::spawn(async move { routes.routing(session, None, false, &model, None).await });
    assert!(matches!(
        fixture.swap().await.unwrap(),
        SwapEnd::GpusChanged
    ));
    let resumed = ready(retry, SPLIT_CONTEXT).await;
    drop(ticket);
    assert!(!next.is_finished());
    assert_eq!(fixture.routes.swap_check(), SwapCheck::Waiting);
    drop(resumed);
    fixture.swap().await.unwrap();
    assert!(matches!(bounded(next).await.unwrap(), Routing::Blocked(_)));
    fixture.routes.set_owners(0);
    assert_eq!(fixture.routes.requested_activity().0, (0, 0));
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_superseded_switch_revokes_waiters_if_the_previous_router_cannot_start() {
    let mut fixture = Fixture::start_on(None, true).await;
    let session = SessionId::new();
    let ticket = fixture.rerouting(session).await;
    let routes = fixture.routes.clone();
    assert!(routes.gpus.has_tickets());
    let waiting = fixture.request(false);
    bounded(async {
        while routes.windows.waiters() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await;

    // Split the transition at the old router's exit. Revert the saved
    // selection after withdrawing the route but before launch_selected
    // checks whether its target is still current.
    let lock = routes.transition.lock().await;
    let managed = fixture.controller.managed.as_mut().unwrap();
    let mut process = managed.process.take().unwrap();
    let permit = process.prepare_stop().await.unwrap();
    routes.current.lock().unwrap().take();
    process.stop_prepared(permit).await.unwrap();
    let store = crate::settings::SettingsStore::open(&fixture.paths.config).unwrap();
    let stamp = store.load().unwrap().stamp;
    store
        .set(&stamp, "capacity.gpus", Some(&format!("[\"{FIRST}\"]")))
        .unwrap();
    fixture.fail.store(1, Ordering::SeqCst);
    // This takes the same pending target and runs the post-stop launch
    // without a window caller that could revoke the tickets for us.
    assert!(bounded(managed.restore_gpus(&fixture.paths)).await.is_err());
    drop(lock);
    assert_eq!(fixture.launches.load(Ordering::SeqCst), 2);
    assert!(routes.gpus.ordinary().is_none());
    assert!(!routes.gpus.has_tickets());
    let status = fixture.status().await;
    assert!(status.process_id.is_none());
    assert!(
        status
            .gpu_switch_error
            .unwrap()
            .contains("restore the previous GPUs")
    );
    assert!(matches!(
        bounded(waiting).await.unwrap(),
        Routing::Blocked(_)
    ));
    fixture
        .controller
        .command(&fixture.paths, EngineCommand::Start)
        .await
        .unwrap();
    drop(ready(fixture.request(false), SINGLE_CONTEXT).await);
    assert!(matches!(
        bounded(routes.routing(session, None, false, &fixture.model, None)).await,
        Routing::Blocked(_)
    ));
    drop(ticket);
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_double_gpu_launch_failure_stops_and_wakes_the_queued_chat() {
    let mut fixture = Fixture::start_on(None, true).await;
    let next = fixture.request(true);
    bounded(fixture.routes.wanted()).await;
    fixture.fail.store(0, Ordering::SeqCst);
    fixture.choose(None).await;
    assert!(fixture.swap().await.is_err());
    assert!(matches!(bounded(next).await.unwrap(), Routing::Blocked(_)));
    assert_eq!(fixture.launches.load(Ordering::SeqCst), 3);
    let status = fixture.status().await;
    assert!(status.process_id.is_none());
    assert!(status.gpus.is_empty());
    assert!(status.gpu_switch_error.unwrap().contains("engine start"));
    assert_eq!(fixture.routes.swap_check(), SwapCheck::None);
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_revert_during_inventory_detection_or_before_stop_preserves_the_router() {
    let mut fixture = Fixture::start_on(None, true).await;
    let store = crate::settings::SettingsStore::open(&fixture.paths.config).unwrap();
    let save = |value| {
        let stamp = store.load().unwrap().stamp;
        store.set(&stamp, "capacity.gpus", value).unwrap();
    };
    let prior = format!("[\"{FIRST}\"]");
    save(None);
    let mut watch = fixture.controller.gpu_watch().unwrap();
    bounded(watch.changed()).await;
    save(Some(&prior));
    bounded(watch.changed()).await;
    assert_eq!(fixture.routes.swap_check(), SwapCheck::None);
    fixture.choose(None).await;
    assert_eq!(fixture.routes.swap_check(), SwapCheck::Due);
    save(Some(&prior));
    assert!(matches!(fixture.swap().await.unwrap(), SwapEnd::Unchanged));
    assert!(fixture.status().await.next_gpus.is_none());
    assert_eq!(fixture.launches.load(Ordering::SeqCst), 1);
    fixture.stop().await;
}

impl EngineRoutes {
    /// Use a real probe transition and a second test router whose worker
    /// is being retired. The owner cannot end its turn until replacement.
    pub(in crate::engine) async fn check_retiring_probe(
        inference: ManagedInference,
        capacity: Arc<GenerationCapacity>,
        start: CapacityStart,
    ) {
        let mut fixture = Fixture::start().await;
        fixture.routes.relaunch(inference, capacity);
        fixture.routes.set_owners(1);
        assert!(fixture.routes.retiring_fixed());
        assert!(!fixture.routes.is_idle());
        let script = super::super::probe::ProbeScript::new(None);
        fixture.controller.script_probes(script);
        let request = CapacityProbeRequest {
            start,
            ..Default::default()
        };
        let Ok((_handle, transition)) = fixture
            .controller
            .begin_probe(&fixture.paths, request)
            .await
        else {
            panic!("expected a probe transition");
        };
        let (controller, end) = tokio::time::timeout(Duration::from_secs(5), transition)
            .await
            .expect("a probe cannot wait on a turn that needs its controller");
        fixture.controller = controller;
        fixture.controller.ended_probe(&end);
        assert_eq!(end.run.phase, CapacityPhase::Deferred);
        assert!(!fixture.routes.dispatch_closed());
        assert_eq!(fixture.launches.load(Ordering::SeqCst), 1);
        fixture.routes.set_owners(0);
        fixture.stop().await;
    }
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn tightening_an_unchanged_gpu_set_drains_only_active_answers() {
    let mut fixture = Fixture::start_on(None, true).await;
    let routes = fixture.routes.clone();
    let active = ready(fixture.request(false), SINGLE_CONTEXT).await;
    let unsent = ready(fixture.request(false), SINGLE_CONTEXT).await;
    let prepared = ready(fixture.request(false), SINGLE_CONTEXT).await;
    let gate = unsent.gate.as_ref().unwrap();
    let mut watch = fixture.controller.gpu_watch().unwrap();
    fixture.lower_budget();
    // One poll sees the lower ceiling. Do not wait for inventory.
    bounded(watch.changed()).await;
    assert!(routes.gpus.tightened());
    assert!(gate.check_dispatch().await.is_err());
    let ticket = gate.reassign_before_send().unwrap();
    assert!(gate.reassign_before_send().is_none());
    drop(unsent);
    assert!(routes.gpus.has_tickets());
    drop(ticket);
    assert!(!routes.gpus.has_tickets());
    // This route already passed through selection. The provider still
    // needs the same order as the gate when generation begins later.
    let request = quip_models::CompletionRequest {
        messages: vec![quip_models::RequestMessage::user("hello")],
        max_output_tokens: Some(64),
        ..Default::default()
    };
    let error = bounded(prepared.provider.stream(request))
        .await
        .unwrap_err();
    assert_eq!(error.kind, quip_models::ErrorKind::Cancelled);
    let ticket = prepared.gate.as_ref().unwrap().reassign_refused().unwrap();
    drop(prepared);
    assert!(routes.gpus.has_tickets());
    drop(ticket);
    assert!(!routes.gpus.has_tickets());
    // The held route in this fixture has not acquired its provider permit.
    // Count the extra requests behind the GPU handoff independently.
    let queued = || routes.child_load(&fixture.model).unwrap().waiting;
    let baseline = queued();
    let mut waiting: Vec<_> = (0..8).map(|_| fixture.request(false)).collect();
    routes.set_owners(24);
    bounded(async {
        while routes.windows.waiters() != 8 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert_eq!(queued(), baseline + 8);
    let other = routes.removals.claim("other-model");
    assert_eq!(queued(), baseline + 8);
    drop(other);
    let cancelled = waiting.pop().unwrap();
    cancelled.abort();
    assert!(cancelled.await.is_err());
    assert_eq!(queued(), baseline + 7);
    bounded(watch.changed()).await;
    assert_eq!(routes.swap_check(), SwapCheck::Waiting);
    assert!(waiting.iter().all(|request| !request.is_finished()));
    assert!(!active.revoked.is_cancelled());
    let old = fixture.status().await;
    let gpu = old.gpu_budgets.iter().find(|b| b.percent == 95).unwrap();
    assert_eq!(gpu.launched_percent, Some(100));
    drop(active);
    // The other owners do not have to finish their turns for this switch.
    assert_eq!(routes.swap_check(), SwapCheck::Due);
    assert!(matches!(
        fixture.swap().await.unwrap(),
        SwapEnd::GpusChanged
    ));
    let new = fixture.status().await;
    assert_ne!(new.process_id, old.process_id);
    assert_eq!(new.gpus, old.gpus);
    assert!(
        new.gpu_budgets
            .iter()
            .any(|b| b.percent == 95 && b.launched_percent == Some(95))
    );
    for request in waiting {
        drop(ready(request, SINGLE_CONTEXT).await);
    }
    assert_eq!(routes.child_load(&fixture.model).unwrap().waiting, 0);
    routes.set_owners(0);
    assert_eq!(routes.local_activity(), (0, 0));
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn an_incompatible_rollback_never_restarts_the_higher_budget() {
    let mut fixture = Fixture::start_on(None, true).await;
    let window = fixture.request(true);
    bounded(fixture.routes.wanted()).await;
    let ordinary = fixture.request(false);
    fixture.lower_budget();
    let mut watch = fixture.controller.gpu_watch().unwrap();
    bounded(watch.changed()).await;
    bounded(watch.changed()).await;
    fixture.fail.store(1, Ordering::SeqCst);
    assert!(fixture.swap().await.is_err());
    // The replacement failed. A third launch on the old, larger cap
    // would work in this fixture, but is no longer authorized.
    assert_eq!(fixture.launches.load(Ordering::SeqCst), 2);
    assert!(!fixture.controller.has_process());
    for request in [window, ordinary, fixture.request(false)] {
        assert!(matches!(
            bounded(request).await.unwrap(),
            Routing::Blocked(_)
        ));
    }
    assert!(
        fixture
            .status()
            .await
            .gpu_switch_error
            .unwrap()
            .contains("saved GPU limits")
    );
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_running_temporary_window_restores_only_the_lower_budget() {
    let mut fixture = Fixture::start_on(None, true).await;
    let request = fixture.request(true);
    fixture.swap().await.unwrap();
    let full = ready(request, FULL_CONTEXT_TOKENS).await;
    fixture.lower_budget();
    let mut watch = fixture.controller.gpu_watch().unwrap();
    bounded(watch.changed()).await;
    let ordinary = fixture.request(false);
    assert!(!full.revoked.is_cancelled());
    drop(full);
    assert_eq!(fixture.routes.swap_check(), SwapCheck::Waiting);
    bounded(watch.changed()).await;
    fixture.swap().await.unwrap();
    assert_eq!(
        fixture
            .routes
            .gpus
            .ordinary()
            .unwrap()
            .choice
            .percent(FIRST),
        95
    );
    drop(ready(ordinary, SINGLE_CONTEXT).await);
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_limit_change_during_window_launch_prevents_the_first_dispatch() {
    let mut fixture = Fixture::start_on(None, true).await;
    let window = fixture.request(true);
    let store = crate::settings::SettingsStore::open(&fixture.paths.config).unwrap();
    let stamp = store.load().unwrap().stamp;
    let launches = fixture.launches.clone();
    let pause = fixture.pause.clone();
    let hold = pause.acquire().await.unwrap();
    let lower = async {
        while launches.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
        let edits = format!(r#"{{ "{FIRST}" = 95 }}"#);
        store.set(&stamp, "capacity.gpus", Some(&edits)).unwrap();
        drop(hold);
    };
    let (result, ()) = tokio::join!(fixture.swap(), bounded(lower));
    assert!(matches!(result.unwrap(), SwapEnd::WindowChanged));
    assert!(
        matches!(bounded(window).await.unwrap(), Routing::Blocked(reason) if reason.contains("GPU limits"))
    );
    assert_eq!(fixture.routes.local_activity(), (0, 0));
    // The launch itself rechecked the settings before the watch tick.
    let mut watch = fixture.controller.gpu_watch().unwrap();
    bounded(watch.changed()).await;
    bounded(watch.changed()).await;
    fixture.swap().await.unwrap();
    assert_eq!(
        fixture
            .routes
            .gpus
            .ordinary()
            .unwrap()
            .choice
            .percent(FIRST),
        95
    );
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_skipped_budget_supersedes_a_failed_expansion_before_the_next_watch_tick() {
    let mut fixture = Fixture::start_on(None, true).await;
    let routes = fixture.routes.clone();
    fixture.set_second_budget(60);
    let mut watch = fixture.controller.gpu_watch().unwrap();
    bounded(watch.changed()).await;
    bounded(watch.changed()).await;
    // A viable split allows the unrestricted singleton to roll back.
    assert!(!routes.gpus.tightened());
    fixture.fail.store(1, Ordering::SeqCst);
    assert!(matches!(fixture.swap().await.unwrap(), SwapEnd::Reverted));
    assert!(fixture.status().await.next_gpus.unwrap().blocked.is_some());
    let active = ready(fixture.request(false), SINGLE_CONTEXT).await;
    let unsent = ready(fixture.request(false), SINGLE_CONTEXT).await;

    // Replace the held choice without waiting for detection.
    fixture.set_second_budget(1);
    let gate = unsent.gate.as_ref().unwrap();
    assert!(gate.check_dispatch().await.is_err());
    assert!(routes.gpus.tightened());
    assert!(!active.revoked.is_cancelled());
    drop(gate.reassign_before_send().unwrap());
    drop(unsent);

    let queued = fixture.request(false);
    bounded(async {
        while routes.windows.waiters() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    // Reverting the edit releases the waiter on the original generation.
    fixture.save_choice(Some(FIRST));
    bounded(fixture.controller.gpu_watch().unwrap().changed()).await;
    drop(ready(queued, SINGLE_CONTEXT).await);
    assert!(!routes.gpus.tightened());
    assert_eq!(fixture.launches.load(Ordering::SeqCst), 3);
    drop(active);
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_failed_skipped_budget_switch_cannot_reopen_an_unrestricted_singleton() {
    let mut fixture = Fixture::start_on(None, true).await;
    fixture.set_second_budget(1);
    let mut watch = fixture.controller.gpu_watch().unwrap();
    bounded(watch.changed()).await;
    bounded(watch.changed()).await;
    assert!(fixture.routes.gpus.tightened());
    fixture.fail.store(1, Ordering::SeqCst);
    assert!(fixture.swap().await.is_err());
    assert_eq!(fixture.launches.load(Ordering::SeqCst), 2);
    assert!(!fixture.controller.has_process());
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_lower_limit_during_failed_expansion_prevents_skipped_budget_rollback() {
    let mut fixture = Fixture::start_on(None, true).await;
    for percent in [1, 60] {
        fixture.set_second_budget(percent);
        let mut watch = fixture.controller.gpu_watch().unwrap();
        bounded(watch.changed()).await;
        bounded(watch.changed()).await;
        if percent == 1 {
            assert!(matches!(
                fixture.swap().await.unwrap(),
                SwapEnd::GpusChanged
            ));
        }
    }
    let routes = fixture.routes.clone();
    assert!(routes.gpus.ordinary().unwrap().skipped_budget);
    let queued = fixture.request(false);
    bounded(async {
        while routes.windows.waiters() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let store = crate::settings::SettingsStore::open(&fixture.paths.config).unwrap();
    let stamp = store.load().unwrap().stamp;
    let pause = fixture.pause.clone();
    let hold = pause.acquire().await.unwrap();
    let launches = fixture.launches.clone();
    fixture.fail.store(2, Ordering::SeqCst);
    let lower = async {
        while launches.load(Ordering::SeqCst) < 3 {
            tokio::task::yield_now().await;
        }
        let edit = format!(r#"{{ "{FIRST}" = 95 }}"#);
        store.set(&stamp, "capacity.gpus", Some(&edit)).unwrap();
        drop(hold);
    };
    let (result, ()) = tokio::join!(fixture.swap(), bounded(lower));
    assert!(result.is_err());
    assert_eq!(launches.load(Ordering::SeqCst), 3);
    assert!(!fixture.controller.has_process());
    assert!(matches!(
        bounded(queued).await.unwrap(),
        Routing::Blocked(_)
    ));
    assert!(
        fixture
            .status()
            .await
            .gpu_switch_error
            .unwrap()
            .contains("saved GPU limits")
    );
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn changing_a_skipped_budget_reflows_only_unsent_requests() {
    use crate::capacity::host::gpu::tests::SECOND;

    let mut fixture = Fixture::start_on(None, true).await;
    let routes = fixture.routes.clone();
    let mut tokens = SINGLE_CONTEXT;
    for (percent, next) in [
        (1, SINGLE_CONTEXT),
        (60, SPLIT_CONTEXT),
        (1, SINGLE_CONTEXT),
    ] {
        let active = ready(fixture.request(false), tokens).await;
        fixture.set_second_budget(percent);
        let mut watch = fixture.controller.gpu_watch().unwrap();
        bounded(watch.changed()).await;
        bounded(watch.changed()).await;
        assert_eq!(routes.swap_check(), SwapCheck::Waiting);
        let queued = fixture.request(false);
        bounded(async {
            while routes.windows.waiters() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(!queued.is_finished());
        assert!(!active.revoked.is_cancelled());
        drop(active);
        assert!(matches!(
            fixture.swap().await.unwrap(),
            SwapEnd::GpusChanged
        ));
        tokens = next;
        drop(ready(queued, tokens).await);
        let launch = routes.gpus.ordinary().unwrap();
        assert_eq!(launch.choice.percent(SECOND), percent);
        assert_eq!(launch.used.contains(&SECOND.to_owned()), percent == 60);
        assert_eq!(routes.child_load(&fixture.model).unwrap().waiting, 0);
    }
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_skipped_budget_withdraws_and_restores_the_full_window_on_the_same_gpu() {
    let mut fixture = Fixture::start_on(None, true).await;
    let ordinary = ready(fixture.request(false), SINGLE_CONTEXT).await;
    fixture.set_second_budget(1);
    // The settings read precedes the inventory watch.
    assert!(!fixture.routes.offers_full_window(&fixture.model));
    let mut watch = fixture.controller.gpu_watch().unwrap();
    bounded(watch.changed()).await;
    bounded(watch.changed()).await;
    assert_eq!(fixture.routes.swap_check(), SwapCheck::Waiting);
    assert!(!ordinary.revoked.is_cancelled());
    drop(ordinary);
    assert!(matches!(
        fixture.swap().await.unwrap(),
        SwapEnd::GpusChanged
    ));
    assert_eq!(fixture.routes.gpus.ordinary().unwrap().used, [FIRST]);
    assert!(!fixture.routes.capacity().full_window);
    assert!(matches!(
        bounded(fixture.request(true)).await.unwrap(),
        Routing::Blocked(_)
    ));

    // A failed return to the uncapped choice must keep the old policy
    // even though rollback restricts the launch to its one used UUID.
    fixture.fail.store(2, Ordering::SeqCst);
    fixture.choose(Some(FIRST)).await;
    assert!(matches!(fixture.swap().await.unwrap(), SwapEnd::Reverted));
    assert!(!fixture.routes.capacity().full_window);
    assert!(!fixture.routes.offers_full_window(&fixture.model));
    drop(ready(fixture.request(false), SINGLE_CONTEXT).await);

    // Supersede the held edit. The next successful change can use the
    // original single-card trial again.
    fixture.choose(None).await;
    fixture.choose(Some(FIRST)).await;
    assert!(matches!(
        fixture.swap().await.unwrap(),
        SwapEnd::GpusChanged
    ));
    assert!(fixture.routes.offers_full_window(&fixture.model));
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_skipped_budget_fences_an_unsent_full_window_before_the_watch_tick() {
    let mut fixture = Fixture::start_on(None, true).await;
    let request = fixture.request(true);
    fixture.swap().await.unwrap();
    let full = ready(request, FULL_CONTEXT_TOKENS).await;
    fixture.set_second_budget(1);
    let gate = full.gate.as_ref().unwrap();
    assert!(gate.check_dispatch().await.is_err());
    assert!(!full.revoked.is_cancelled());
    drop(gate.reassign_before_send().unwrap());
    drop(full);
    let mut watch = fixture.controller.gpu_watch().unwrap();
    bounded(watch.changed()).await;
    bounded(watch.changed()).await;
    fixture.swap().await.unwrap();
    assert_eq!(fixture.routes.gpus.ordinary().unwrap().used, [FIRST]);
    assert!(!fixture.routes.offers_full_window(&fixture.model));
    drop(ready(fixture.request(false), SINGLE_CONTEXT).await);
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_budget_increase_takes_a_request_boundary_under_continuous_demand() {
    let mut fixture = Fixture::start_on(None, true).await;
    let routes = fixture.routes.clone();
    fixture.lower_budget();
    let mut watch = fixture.controller.gpu_watch().unwrap();
    bounded(watch.changed()).await;
    bounded(watch.changed()).await;
    assert!(matches!(
        fixture.swap().await.unwrap(),
        SwapEnd::GpusChanged
    ));
    let active = ready(fixture.request(false), SINGLE_CONTEXT).await;
    routes.set_owners(12);
    fixture.choose(Some(FIRST)).await;
    assert_eq!(routes.swap_check(), SwapCheck::Waiting);
    let queued = fixture.request(false);
    bounded(async {
        while routes.windows.waiters() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(!active.revoked.is_cancelled());
    assert!(!queued.is_finished());
    drop(active);
    assert_eq!(routes.swap_check(), SwapCheck::Due);
    assert!(matches!(
        fixture.swap().await.unwrap(),
        SwapEnd::GpusChanged
    ));
    drop(ready(queued, SINGLE_CONTEXT).await);
    assert!(
        fixture
            .status()
            .await
            .gpu_budgets
            .iter()
            .any(|gpu| gpu.launched_percent == Some(100))
    );
    routes.set_owners(0);
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_late_retirement_ticket_can_request_a_window_without_displacing_the_head() {
    for (cancel_old, cancel_head) in [(false, false), (true, false), (false, true)] {
        let mut fixture = Fixture::start().await;
        let routes = fixture.routes.clone();
        let owner = SessionId::new();
        // Capture the order of an unsent assignment. Its model preferences
        // can change before it re-enters the queue on the replacement.
        let order = routes.gpus.order((owner, None)).unwrap();
        let head = fixture.request(true);
        bounded(routes.wanted()).await;
        let original = routes.windows.pending().unwrap();
        let ticket = order.preserve();
        assert_eq!(routes.swap_check(), SwapCheck::Waiting);
        let model = fixture.model.clone();
        let retry = tokio::spawn({
            let routes = routes.clone();
            async move {
                routes
                    .routing(owner, None, false, &model, Some(FULL_CONTEXT_TOKENS))
                    .await
            }
        });
        bounded(async {
            while routes.windows.pending() == Some(original) && !retry.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert_eq!(routes.windows.pending(), Some((owner, None)));
        assert!(!head.is_finished());
        let head = if cancel_head {
            head.abort();
            assert!(matches!(head.await, Err(error) if error.is_cancelled()));
            None
        } else {
            Some(head)
        };
        if cancel_old {
            retry.abort();
            assert!(matches!(retry.await, Err(error) if error.is_cancelled()));
            drop(ticket);
        } else {
            fixture.swap().await.unwrap();
            let active = ready(retry, FULL_CONTEXT_TOKENS).await;
            drop(ticket);
            assert!(head.as_ref().is_none_or(|next| !next.is_finished()));
            drop(active);
            fixture.swap().await.unwrap();
            assert!(!routes.temporary_window());
        }
        if let Some(head) = head {
            assert_eq!(routes.windows.pending(), Some(original));
            fixture.swap().await.unwrap();
            drop(ready(head, FULL_CONTEXT_TOKENS).await);
            fixture.swap().await.unwrap();
        }
        assert!(routes.windows.pending().is_none());
        assert!(!routes.temporary_window());
        assert!(!routes.stop_would_interrupt());
        fixture.stop().await;
    }
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_pending_model_upgrade_can_drain_ahead_of_a_later_dedicated_window() {
    for cancel in [true, false] {
        let mut fixture = Fixture::start().await;
        let routes = fixture.routes.clone();
        let owner = SessionId::new();
        let order = routes.gpus.order((owner, None)).unwrap();
        let head = fixture.request(true);
        bounded(routes.wanted()).await;
        let original = routes.windows.pending().unwrap();
        let ticket = order.preserve();
        let mut addition = routes.capacity().models[0].clone();
        addition.id = "added-model".to_owned();
        routes.inventory().added.push(addition.clone());
        assert_eq!(routes.swap_check(), SwapCheck::Waiting);
        let retry = tokio::spawn({
            let routes = routes.clone();
            let model = addition.id.clone();
            async move { routes.routing(owner, None, false, &model, None).await }
        });
        bounded(routes.wanted()).await;
        assert_eq!(routes.inventory().waiters, 1);
        assert_eq!(routes.swap_check(), SwapCheck::Due);
        assert_eq!(routes.windows.pending(), Some(original));
        if cancel {
            retry.abort();
            assert!(matches!(retry.await, Err(error) if error.is_cancelled()));
        } else {
            routes.swap_failed(vec![addition], None, "launch failed".into(), 0);
            routes.generations.send_modify(|n| *n += 1);
            assert!(matches!(bounded(retry).await.unwrap(), Routing::Blocked(_)));
        }
        assert_eq!(routes.inventory().waiters, 0);
        drop(ticket);
        assert_eq!(routes.swap_check(), SwapCheck::Due);
        fixture.swap().await.unwrap();
        drop(ready(head, FULL_CONTEXT_TOKENS).await);
        fixture.swap().await.unwrap();
        fixture.stop().await;
    }
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_probe_yields_to_a_chat_waiting_for_an_installed_model() {
    for start in [CapacityStart::Idle, CapacityStart::TurnBoundary] {
        check_probe_with_waiting_chat(start).await;
    }
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_probe_yields_to_a_window_while_a_lower_gpu_limit_is_being_read() {
    check_probe_with_waiting_chat(CapacityStart::RequestBoundary).await;
}

#[cfg(target_arch = "x86_64")]
async fn check_probe_with_waiting_chat(start: CapacityStart) {
    let mut fixture = Fixture::start_on(None, true).await;
    fixture.install_other().await;
    let routes = fixture.routes.clone();
    let waiting = tokio::spawn({
        let routes = routes.clone();
        async move {
            routes
                .routing(SessionId::new(), None, false, "qwen4-standard", None)
                .await
        }
    });
    bounded(async {
        while routes.inventory().waiters == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let window = if start == CapacityStart::RequestBoundary {
        let head = fixture.request(true);
        bounded(async {
            while routes.windows.pending().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        let mut watch = fixture.controller.gpu_watch().unwrap();
        fixture.lower_budget();
        bounded(watch.changed()).await;
        assert!(routes.gpus.reading_limit() && !routes.gpus.pending());
        assert!(routes.window_check().is_none());
        Some(head)
    } else {
        None
    };
    routes.set_owners(1 + usize::from(window.is_some()));
    let before = fixture.status().await.process_id.unwrap();
    let script = ProbeScript::new(None);
    script.release();
    fixture.controller.script_probes(script.clone());
    let request = CapacityProbeRequest {
        start,
        ..Default::default()
    };
    let Ok((_handle, transition)) = fixture
        .controller
        .begin_probe(&fixture.paths, request)
        .await
    else {
        panic!("expected a probe transition");
    };
    let (controller, end) = tokio::time::timeout(Duration::from_secs(5), transition)
        .await
        .expect("a probe cannot drain a turn waiting on its controller");
    fixture.controller = controller;
    fixture.controller.ended_probe(&end);
    assert_eq!(end.run.phase, CapacityPhase::Deferred);
    assert!(script.trigger().is_none());
    assert_eq!(fixture.status().await.process_id, Some(before));
    assert!(!routes.dispatch_closed());
    if let Some(head) = window {
        assert!(routes.windows.pending().is_some());
        head.abort();
        assert!(matches!(head.await, Err(error) if error.is_cancelled()));
        waiting.abort();
        assert!(matches!(waiting.await, Err(error) if error.is_cancelled()));
    } else {
        fixture.swap().await.unwrap();
        assert!(matches!(bounded(waiting).await.unwrap(), Routing::Ready(_)));
    }
    routes.set_owners(0);
    assert_eq!(routes.inventory().waiters, 0);
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_cancelled_window_cannot_hand_its_stop_check_to_a_later_chat() {
    let mut fixture = Fixture::start().await;
    let routes = fixture.routes.clone();
    let owner = SessionId::new();
    let first = routes.gpus.order((owner, None)).unwrap();
    let second = routes.gpus.order((SessionId::new(), None)).unwrap();
    let head = fixture.request(true);
    bounded(routes.wanted()).await;
    let original = routes.windows.pending().unwrap();
    let first = first.preserve();
    let second = second.preserve();
    let retry = tokio::spawn({
        let routes = routes.clone();
        let model = fixture.model.clone();
        async move {
            routes
                .routing(owner, None, false, &model, Some(FULL_CONTEXT_TOKENS))
                .await
        }
    });
    bounded(routes.wanted()).await;
    assert_eq!(routes.windows.pending(), Some((owner, None)));
    let result = {
        let mut swap = std::pin::pin!(fixture.swap());
        // Let the transition start checking the current process.
        tokio::select! {
            biased;
            _ = &mut swap => panic!("expected an asynchronous stop check"),
            () = std::future::ready(()) => {}
        }
        retry.abort();
        assert!(matches!(retry.await, Err(error) if error.is_cancelled()));
        drop(first);
        assert_eq!(routes.swap_check(), SwapCheck::Waiting);
        assert_eq!(routes.windows.pending(), Some(original));
        swap.await.unwrap()
    };
    assert!(matches!(result, SwapEnd::Unchanged));
    assert_eq!(routes.windows.pending(), Some(original));
    assert!(!head.is_finished());
    drop(second);
    fixture.swap().await.unwrap();
    drop(ready(head, FULL_CONTEXT_TOKENS).await);
    fixture.swap().await.unwrap();
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_cancelled_waiter_cannot_turn_a_drain_into_a_probe_during_another_turn() {
    let mut fixture = Fixture::start().await;
    let routes = fixture.routes.clone();
    let run = RunId::new();
    let waiting = fixture.request_run(true, Some(run));
    bounded(routes.wanted()).await;
    routes.set_owners(2);
    let hold = routes.transition.lock().await;
    let script = ProbeScript::new(None);
    script.release();
    fixture.controller.script_probes(script.clone());
    let request = CapacityProbeRequest {
        start: CapacityStart::Idle,
        ..Default::default()
    };
    let Ok((handle, transition)) = fixture
        .controller
        .begin_probe(&fixture.paths, request)
        .await
    else {
        panic!("expected a probe transition");
    };
    let cancel = async {
        while !routes.dispatch_closed() {
            tokio::task::yield_now().await;
        }
        let queue = handle.engine_status(Some(&routes));
        assert_eq!(
            queue.assignments,
            [EngineAssignment {
                run,
                admitted: false,
                slot: None,
                reserved_tokens: None,
            }]
        );
        assert!(queue.pool.is_none());
        // Only the chat that prompted the probe to yield goes away.
        waiting.abort();
        assert!(matches!(waiting.await, Err(error) if error.is_cancelled()));
        assert!(handle.engine_status(Some(&routes)).assignments.is_empty());
        routes.set_owners(1);
        assert!(!routes.drain_ready());
        drop(hold);
    };
    let ((controller, end), ()) = bounded(async { tokio::join!(transition, cancel) }).await;
    fixture.controller = controller;
    fixture.controller.ended_probe(&end);
    assert_eq!(end.run.phase, CapacityPhase::Deferred);
    assert!(script.trigger().is_none());
    assert!(!routes.dispatch_closed());
    routes.set_owners(0);
    fixture.stop().await;
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn a_request_queued_during_probe_drain_survives_the_production_restart() {
    use crate::engine::controller::probe::script::{ProbeScript, ScriptedResult};

    let mut fixture = Fixture::start().await;
    let script = ProbeScript::new(Some(ScriptedResult {
        context_tokens: SINGLE_CONTEXT,
        instances: 1,
    }));
    fixture.controller.script_probes(script.clone());
    let active = ready(fixture.request(false), SINGLE_CONTEXT).await;
    let routes = fixture.routes.clone();
    let (_handle, transition) = fixture
        .controller
        .begin_probe(
            &fixture.paths,
            CapacityProbeRequest {
                start: CapacityStart::RequestBoundary,
                dry_run: true,
                ..Default::default()
            },
        )
        .await
        .unwrap_or_else(|error| panic!("probe refused: {:?}", error.1));
    let during = async {
        while !routes.dispatch.probing.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
        let mut next =
            Box::pin(routes.route_model(SessionId::new(), None, false, &fixture.model, None));
        tokio::select! {
            biased;
            _ = &mut next => panic!("passed the probe transition"),
            () = std::future::ready(()) => {}
        }
        assert_eq!(routes.windows.waiters(), 1);
        drop(active);
        script.measuring().await;
        script.release();
        next.await
    };
    let ((controller, end), next) = bounded(async { tokio::join!(transition, during) }).await;
    fixture.controller = controller;
    fixture.controller.ended_probe(&end);
    assert_eq!(
        next.expect("request survived the probe").context_tokens,
        Some(SINGLE_CONTEXT)
    );
    fixture.stop().await;
}

#[tokio::test]
async fn a_window_wait_is_visible_until_route_or_cancellation_without_private_run_ids() {
    let fixture = Fixture::start().await;
    let routes = fixture.routes.clone();
    let hold = routes.windows.enter().await;
    let visible = RunId::new();
    let request =
        |id, private| Box::pin(routes.routing(SessionId::new(), id, private, &fixture.model, None));
    let mut first = request(Some(visible), false);
    let mut second = request(Some(visible), false);
    let mut hidden = request(Some(RunId::new()), true);
    let mut anonymous = request(None, false);
    for pending in [&mut first, &mut second, &mut hidden, &mut anonymous] {
        tokio::select! {
            biased;
            _ = pending.as_mut() => panic!("passed the held window permit"),
            () = std::future::ready(()) => {}
        }
    }
    let queued = EngineAssignment {
        run: visible,
        admitted: false,
        slot: None,
        reserved_tokens: None,
    };
    let (counts, assignments) = routes.requested_activity();
    assert_eq!(counts, (0, 4));
    assert_eq!(assignments, [queued]);
    drop(first);
    drop(anonymous);
    assert_eq!(routes.requested_activity(), ((0, 2), vec![queued]));
    drop(second);
    assert_eq!(routes.requested_activity(), ((0, 1), vec![]));
    drop(hidden);
    assert_eq!(routes.requested_activity(), ((0, 0), vec![]));

    // The assignment replaces the wait record without a second display row.
    let mut next = request(Some(visible), false);
    tokio::select! {
        biased;
        _ = next.as_mut() => panic!("passed the held window permit"),
        () = std::future::ready(()) => {}
    }
    assert_eq!(routes.requested_activity().1, [queued]);
    drop(hold);
    let Routing::Ready(route) = bounded(next).await else {
        panic!("route refused")
    };
    assert_eq!(routes.windows.waiters(), 0);
    assert_eq!(routes.requested_activity().1, [queued]);
    let mut claim = routes.removals.claim(&fixture.model);
    let duplicate = routes.windows.waiting(Some(visible), &mut claim);
    assert_eq!(routes.requested_activity(), ((0, 2), vec![queued]));
    drop(duplicate);
    drop(claim);
    drop(route);
    assert_eq!(routes.requested_activity(), ((0, 0), vec![]));
    fixture.stop().await;
}

#[tokio::test]
async fn a_published_window_counts_once_before_the_caller_collects_its_route() {
    let mut fixture = Fixture::start().await;
    let routes = fixture.routes.clone();
    let model = fixture.model.clone();
    let run = RunId::new();
    let mut request = Box::pin(routes.routing(
        SessionId::new(),
        Some(run),
        false,
        &model,
        Some(FULL_CONTEXT_TOKENS),
    ));
    tokio::select! {
        biased;
        _ = request.as_mut() => panic!("expected a window switch"),
        () = bounded(routes.wanted()) => {}
    }
    let queued = EngineAssignment {
        run,
        admitted: false,
        slot: None,
        reserved_tokens: None,
    };
    assert_eq!(routes.requested_activity(), ((0, 1), vec![queued]));
    assert!(matches!(
        fixture.swap().await.unwrap(),
        SwapEnd::WindowChanged
    ));
    // The caller has not polled the receiver. Its scheduling guard is
    // still alive, but the generation already owns this request.
    assert_eq!(routes.windows.waiters(), 1);
    assert_eq!(routes.requested_activity(), ((0, 1), vec![queued]));
    let Routing::Ready(route) = bounded(request).await else {
        panic!("expected the new route")
    };
    assert_eq!(routes.windows.waiters(), 0);
    assert_eq!(routes.requested_activity(), ((0, 1), vec![queued]));
    drop(route);
    fixture.swap().await.unwrap();
    fixture.stop().await;
}
