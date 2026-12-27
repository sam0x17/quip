use super::*;
use crate::{
    capacity::host::gpu::{
        GpuComputeApp, GpuDetails, GpuDevice, GpuFreeMemory, GpuUsage,
        tests::{FIRST, FakeGpus, SECOND, indexed},
    },
    engine::controller::{EngineController, EnginePlan, SwapCheck, SwapEnd},
};
use quip_agent::executor::InferenceRoute;
use quip_types::{EngineCommand, SessionId};
use std::{
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::Duration,
};
use tokio::time::timeout;

mod mixed;

#[derive(Default)]
struct Pressure {
    inventory: FakeGpus,
    short: AtomicBool,
    all_free: AtomicBool,
    free_reads: AtomicUsize,
    duplicate: bool,
    unreadable: AtomicBool,
    fail_inventory: AtomicBool,
    mismatched_driver: AtomicBool,
    foreign: AtomicBool,
    on_devices: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    after_apps: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

fn foreign_job() -> GpuComputeApp {
    GpuComputeApp {
        gpu_uuid: SECOND.into(),
        pid: 24,
        used_mib: Some(1),
    }
}

impl GpuInventory for Pressure {
    fn devices(&self) -> std::io::Result<Vec<GpuDevice>> {
        // Run on the inventory thread, after the controller claimed the
        // pending request and before it can start stopping the old router.
        let hook = self.on_devices.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        if self.fail_inventory.swap(false, Ordering::SeqCst) {
            return Err(std::io::Error::other("inventory unavailable"));
        }
        let mut devices = self.inventory.devices()?;
        if self.mismatched_driver.swap(false, Ordering::SeqCst) {
            devices[1].driver = Some("595.91.08".into());
        }
        Ok(devices)
    }
    fn details(&self) -> std::io::Result<Vec<GpuDetails>> {
        self.inventory.details()
    }
    fn usage(&self) -> std::io::Result<Vec<GpuUsage>> {
        self.inventory.usage()
    }
    fn compute_apps(&self) -> std::io::Result<Vec<GpuComputeApp>> {
        let mut apps = self.inventory.compute_apps()?;
        if self.foreign.load(Ordering::SeqCst) {
            apps.push(foreign_job());
        }
        let after = self.after_apps.lock().unwrap().take();
        if let Some(after) = after {
            after();
        }
        Ok(apps)
    }
    fn available_ram_kib(&self) -> Option<u64> {
        self.inventory.available_ram_kib()
    }
    fn free_memory(&self) -> std::io::Result<Vec<GpuFreeMemory>> {
        self.free_reads.fetch_add(1, Ordering::SeqCst);
        if self.unreadable.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("driver unavailable"));
        }
        let mut free = self.inventory.free_memory()?;
        if self.all_free.load(Ordering::SeqCst) {
            for row in &mut free {
                row.free_mib = Some(24_564);
            }
        }
        if self.short.load(Ordering::SeqCst) {
            free[0].free_mib = Some(512);
        }
        if self.duplicate {
            free.push(free[0].clone());
        }
        Ok(free)
    }
}

const SMALL: u64 = 131_072;
const LARGE: u64 = 262_144;

async fn swap(controller: &mut EngineController, paths: &RuntimePaths) -> SwapEnd {
    assert_eq!(controller.routes().unwrap().swap_check(), SwapCheck::Due);
    controller.begin_swap();
    let end = controller.swap_inventory(paths).await.unwrap();
    controller.ended_swap();
    end
}

async fn dispatch(route: &InferenceRoute, routes: &EngineRoutes) {
    let gate = route.gate.as_ref().unwrap();
    let _lease = gate.acquire().unwrap();
    let _permit = route.permit.acquire().await.unwrap();
    gate.check_dispatch().await.unwrap();
    assert_eq!(routes.resident().as_deref(), Some(PRIMARY));
}

async fn after_idle(
    controller: &mut EngineController,
    paths: &RuntimePaths,
    pressure: &Pressure,
    worker: &Path,
) {
    let routes = controller.routes().unwrap();
    // Let the real idle task unload the child before changing both the
    // fake driver's placement inventory and the router's admission read.
    while !worker.join("unloads").exists() {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let (_, status) = controller
        .process()
        .unwrap()
        .status()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.loaded_models, 0);
    pressure.foreign.store(true, Ordering::SeqCst);
    std::fs::write(worker.join("foreign-job"), []).unwrap();

    let session = SessionId::new();
    let request = || routes.route_model(session, None, false, PRIMARY, Some(SMALL));
    let waiting = request().await.unwrap();
    let ticket = {
        let gate = waiting.gate.as_ref().unwrap();
        let _lease = gate.acquire().unwrap();
        let _permit = waiting.permit.acquire().await.unwrap();
        let mut check = gate.check_dispatch();
        while controller.process().unwrap().gpu_wait().is_none() {
            tokio::select! {
                result = &mut check => panic!("expected a GPU wait, got {result:?}"),
                () = tokio::time::sleep(Duration::from_millis(25)) => {}
            }
        }
        controller.observe_gpu_wait();
        assert_eq!(routes.swap_check(), SwapCheck::Waiting);
        let ticket = gate.reroute().await;
        assert!(!waiting.revoked.is_cancelled());
        ticket
    };
    drop(waiting);

    // Keep the original ticket across the ordinary restore and fresh
    // selection. Neither the blocked secondary nor the split may load.
    let mut retry = Box::pin(request());
    for _ in 0..2 {
        tokio::select! {
            biased;
            _ = &mut retry => panic!("assigned before reselecting a free GPU"),
            () = std::future::ready(()) => {}
        }
        assert!(matches!(
            swap(controller, paths).await,
            SwapEnd::WindowChanged
        ));
    }
    let route = retry.await.unwrap();
    drop(ticket);
    assert_eq!(route.context_tokens, Some(SMALL));
    assert_eq!(routes.choices_of(PRIMARY).effective(None), LARGE);
    assert_eq!(routes.swap_check(), SwapCheck::None);
    dispatch(&route, &routes).await;
}

fn request(
    routes: &Arc<EngineRoutes>,
    window: Option<u64>,
) -> tokio::task::JoinHandle<InferenceRoute> {
    let routes = routes.clone();
    tokio::spawn(async move {
        routes
            .route_model(SessionId::new(), None, false, PRIMARY, window)
            .await
            .expect("routed request")
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Demand {
    Growth,
    Larger,
    Concurrent,
    Busy,
    LessFree,
    Reverse,
    Failed,
    Cancel,
    Simultaneous,
    Sharing,
    DefaultSmall,
    SmallFirst,
    LargeFirst,
    LatePressure,
    StaleReading,
    RestartDuringRead,
    RenewedPressure,
    EarlyRecovery,
    Sustained,
    Unreadable,
    StopParked,
    CancelLaunch,
    Exit,
    Capped,
    SkippedBudget,
    Duplicate,
    LostSpace,
    Unsent,
    Edited,
    Preempted,
    AfterIdle,
}

async fn switches(case: Demand) {
    let late = matches!(
        case,
        Demand::LatePressure | Demand::StaleReading | Demand::RestartDuringRead
    );
    let mixed = matches!(
        case,
        Demand::SmallFirst | Demand::LargeFirst | Demand::EarlyRecovery | Demand::Sustained
    );
    let parked = matches!(case, Demand::Unreadable | Demand::StopParked);
    let competing = mixed
        || parked
        || matches!(
            case,
            Demand::Sharing
                | Demand::DefaultSmall
                | Demand::SkippedBudget
                | Demand::RenewedPressure
        );
    let preferred = if competing
        || late
        || matches!(
            case,
            Demand::Busy | Demand::LessFree | Demand::Reverse | Demand::Capped | Demand::Duplicate
        ) {
        FIRST
    } else {
        SECOND
    };
    let root = tempfile::tempdir().unwrap();
    let (mut plan, paths) = fixture(root.path());
    let mut inventory = two_rtx_4090s();
    inventory.details = Some(vec![indexed(FIRST, 0), indexed(SECOND, 1)]);
    if case == Demand::Reverse || late {
        inventory.details = Some(vec![indexed(SECOND, 0), indexed(FIRST, 1)]);
    }
    inventory.free = vec![
        GpuFreeMemory {
            uuid: SECOND.into(),
            free_mib: Some(24_000),
        },
        GpuFreeMemory {
            uuid: FIRST.into(),
            free_mib: Some(24_000),
        },
    ];
    if case == Demand::DefaultSmall {
        plan.managed.context_tokens = Some(SMALL as u32);
    }
    if matches!(case, Demand::Capped | Demand::DefaultSmall) {
        plan = plan.with_gpu_choice(GpuChoiceReader::new(
            None,
            GpuChoice::budgets([(FIRST.into(), 100), (SECOND.into(), 60)].into()),
        ));
    }
    if matches!(case, Demand::AfterIdle | Demand::Growth) {
        plan.managed.idle_timeout_seconds = 1;
    }
    let budget_store = (case == Demand::SkippedBudget).then(|| {
        let store = plan.gpu_choice.store.clone().unwrap();
        mixed::save_budget(&store, 60);
        store
    });
    let pressure = Arc::new(Pressure {
        inventory,
        foreign: AtomicBool::new(competing || case == Demand::Busy),
        short: AtomicBool::new(case == Demand::LessFree),
        duplicate: case == Demand::Duplicate,
        ..Default::default()
    });
    plan = plan.with_inventory(pressure.clone());
    let launches = Arc::new(AtomicUsize::new(0));
    let secondary = Arc::new(Mutex::new(None));
    plan.launch = Some(Arc::new({
        let root = root.path().to_path_buf();
        let count = launches.clone();
        let pressure = pressure.clone();
        let store = plan.gpu_choice.store.clone();
        let secondary = secondary.clone();
        move |primary, others, stores, layout| {
            let index = count.fetch_add(1, Ordering::SeqCst);
            let cards = primary.gpu_reading.as_ref().unwrap().selection.launched();
            if layout.shared_pool().is_some() && cards.len() == 1 {
                assert_eq!(primary.context_tokens, SMALL as u32);
                assert_eq!(primary.output_tokens, 32_768);
            }
            if case == Demand::Growth {
                assert_eq!(cards.len(), 2);
                if index == 0 {
                    *secondary.lock().unwrap() = Some(primary.working_directory.clone());
                }
                assert_eq!(layout.sequences(), 5);
                assert!(layout.shared_pool().is_some());
                assert_eq!(u64::from(primary.context_tokens), LARGE);
            } else if index == 1 {
                assert_eq!(cards.len(), 1);
                assert_eq!(cards[0].device.uuid, preferred);
                assert_eq!(u64::from(primary.context_tokens), SMALL);
                assert!(others.is_empty());
                if case == Demand::LostSpace {
                    pressure.short.store(true, Ordering::SeqCst);
                }
                if case == Demand::Edited {
                    choose(store.as_ref().unwrap(), Some(&format!(r#"["{FIRST}"]"#)));
                }
                if case == Demand::AfterIdle {
                    *secondary.lock().unwrap() = Some(primary.working_directory.clone());
                }
                if case == Demand::Failed {
                    return Box::pin(async { Err(LlamaError::StartupExit) });
                }
            } else if index == 2
                && matches!(
                    case,
                    Demand::LostSpace | Demand::Edited | Demand::SkippedBudget
                )
                || index == 3 && case == Demand::AfterIdle
            {
                assert_eq!(cards.len(), 1);
                assert_eq!(cards[0].device.uuid, FIRST);
                assert_eq!(u64::from(primary.context_tokens), SMALL);
                assert!(others.is_empty());
            } else {
                assert_eq!(cards.len(), 2);
                let limit = if case == Demand::DefaultSmall {
                    SMALL
                } else {
                    LARGE
                };
                assert_eq!(u64::from(primary.context_tokens), limit);
            }
            let busy =
                (competing && index == 0).then(|| primary.working_directory.join("foreign-job"));
            let runtime = private(root.join(format!("worker-{index}")));
            let slot = (cards.len() == 1 && layout.shared_pool().is_none())
                .then(|| primary.working_directory.join("fixed-slot"));
            Box::pin(async move {
                let engine =
                    launch_fixture_worker(primary, others, stores, runtime, layout).await?;
                if let Some(path) = busy {
                    std::fs::write(path, []).unwrap();
                }
                // The fake model should exit on router pipe closure.
                if let Some(slot) = slot {
                    std::fs::write(slot, SMALL.to_string()).unwrap();
                }
                Ok(engine)
            })
        }
    }));
    let (mut controller, _) =
        EngineController::initialize(&paths, Some(EnginePlan::Llama(plan)), None)
            .await
            .unwrap();
    let routes = controller.routes().unwrap();
    let capacity = crate::capacity::read_applied(&paths.state).unwrap();
    if case == Demand::Growth {
        let work = secondary.lock().unwrap().take().unwrap();
        grow_cache(&mut controller, &paths, &pressure, &work).await;
        assert_eq!(launches.load(Ordering::SeqCst), 2);
        return finish(controller, &paths, capacity.unwrap(), case).await;
    }
    if case == Demand::DefaultSmall {
        mixed::default_small(&mut controller, &paths).await;
        assert_eq!(launches.load(Ordering::SeqCst), 2);
        return finish(controller, &paths, capacity.unwrap(), case).await;
    }
    if let Some(store) = budget_store {
        mixed::tighten(&mut controller, &paths, &pressure, &store).await;
        assert_eq!(launches.load(Ordering::SeqCst), 3);
        return finish(controller, &paths, capacity.unwrap(), case).await;
    }
    if parked {
        mixed::parked(&mut controller, &paths, &pressure, case).await;
        return;
    }
    if mixed || late || case == Demand::RenewedPressure {
        if case == Demand::Sustained {
            mixed::sustained(&mut controller, &paths, &pressure).await;
        } else {
            mixed::exercise(&mut controller, &paths, &pressure, case).await;
        }
        let expected = if case == Demand::EarlyRecovery { 1 } else { 3 };
        assert_eq!(launches.load(Ordering::SeqCst), expected);
        return finish(controller, &paths, capacity.unwrap(), case).await;
    }
    let first = request(&routes, Some(SMALL));
    tokio::task::yield_now().await;
    assert!(!first.is_finished());
    if case == Demand::Preempted {
        let original = controller.monitor().process_id.unwrap();
        let pending = routes.clone();
        *pressure.on_devices.lock().unwrap() = Some(Box::new(move || assert!(pending.stop_swap())));
        assert!(matches!(
            swap(&mut controller, &paths).await,
            SwapEnd::Unchanged
        ));
        assert!(pressure.on_devices.lock().unwrap().is_none());
        assert_eq!(controller.monitor().process_id, Some(original));
        assert_eq!(launches.load(Ordering::SeqCst), 1);
        assert_eq!(routes.swap_check(), SwapCheck::Due);
        assert!(!first.is_finished());
        // The same request now goes through the normal success path.
    }
    if case == Demand::Cancel {
        first.abort();
        assert!(first.await.err().unwrap().is_cancelled());
        assert_ne!(routes.swap_check(), SwapCheck::Due);
        assert_eq!(launches.load(Ordering::SeqCst), 1);
    } else if case == Demand::Sharing {
        let mut ready = vec![first];
        for _ in 1..5 {
            ready.push(request(&routes, Some(SMALL)));
        }
        tokio::task::yield_now().await;
        let _ = swap(&mut controller, &paths).await;
        let mut assigned = Vec::new();
        for ticket in ready {
            let route = ticket.await.unwrap();
            assert_eq!(route.context_tokens, Some(SMALL));
            assert_eq!(
                route.gate.as_ref().unwrap().hardware(),
                quip_types::GenerationHardware::rtx_4090(1)
            );
            assigned.push(route);
        }
        // Dispatch through the actual loader. A split that simply
        // grants every route a window will hang on the foreign process.
        for route in &assigned {
            timeout(Duration::from_secs(5), dispatch(route, &routes))
                .await
                .unwrap();
        }
        assert_eq!(launches.load(Ordering::SeqCst), 2);
        assert_eq!(routes.swap_check(), SwapCheck::None);
        // An ongoing answer must never be revoked when pressure lifts.
        // Competing small chats alone should recover the split.
        let mut watcher = controller.gpu_watch().unwrap();
        let held = assigned[0].permit.acquire().await.unwrap();
        watcher.changed().await;
        watcher.changed().await;
        assert_eq!(routes.swap_check(), SwapCheck::None);
        pressure.foreign.store(false, Ordering::SeqCst);
        timeout(Duration::from_secs(8), async {
            while routes.swap_check() == SwapCheck::None {
                watcher.changed().await;
            }
        })
        .await
        .expect("capacity must recover without a new request");
        assert_eq!(routes.swap_check(), SwapCheck::Waiting);
        assert!(assigned.iter().all(|r| !r.revoked.is_cancelled()));
        drop(held);
        drop(assigned);
        assert_eq!(routes.swap_check(), SwapCheck::Due);
        let full = request(&routes, Some(LARGE));
        tokio::task::yield_now().await;
        assert!(matches!(
            swap(&mut controller, &paths).await,
            SwapEnd::WindowChanged
        ));
        let full = full.await.unwrap();
        assert_eq!(
            full.gate.as_ref().unwrap().hardware(),
            quip_types::GenerationHardware::rtx_4090(2)
        );
        assert_eq!(full.context_tokens, Some(LARGE));
        assert_eq!(launches.load(Ordering::SeqCst), 3);
    } else if case == Demand::Simultaneous {
        let second = request(&routes, Some(SMALL));
        tokio::task::yield_now().await;
        assert!(matches!(
            swap(&mut controller, &paths).await,
            SwapEnd::Unchanged
        ));
        let a = first.await.unwrap();
        let b = second.await.unwrap();
        assert_eq!(
            (a.context_tokens, b.context_tokens),
            (Some(SMALL), Some(SMALL))
        );
        assert_eq!(launches.load(Ordering::SeqCst), 1);
    } else if case == Demand::CancelLaunch {
        let abort = async {
            while launches.load(Ordering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }
            first.abort();
            assert!(first.await.err().unwrap().is_cancelled());
        };
        let (end, ()) = tokio::join!(swap(&mut controller, &paths), abort);
        assert!(matches!(end, SwapEnd::Reverted));
        assert_eq!(
            request(&routes, None).await.unwrap().context_tokens,
            Some(LARGE)
        );
        assert_eq!(launches.load(Ordering::SeqCst), 3);
    } else if case == Demand::Edited {
        // No GPU watcher runs in this test. The launch must reread the
        // saved selection before choosing what can safely be restored.
        let end = swap(&mut controller, &paths).await;
        assert!(matches!(end, SwapEnd::Reverted));
        let route = first.await.unwrap();
        assert_eq!(route.context_tokens, Some(SMALL));
        assert_eq!(launches.load(Ordering::SeqCst), 3);
        assert_eq!(routes.swap_check(), SwapCheck::None);
        assert_eq!(routes.choices_of(PRIMARY).effective(None), SMALL);
        assert!(controller.monitor().next_gpus.is_none());
        dispatch(&route, &routes).await;
    } else if case == Demand::Failed {
        assert!(matches!(
            swap(&mut controller, &paths).await,
            SwapEnd::Reverted
        ));
        assert_eq!(first.await.unwrap().context_tokens, Some(SMALL));
        assert_eq!(
            request(&routes, Some(SMALL)).await.unwrap().context_tokens,
            Some(SMALL)
        );
        assert_eq!(launches.load(Ordering::SeqCst), 3);
    } else {
        assert!(matches!(
            swap(&mut controller, &paths).await,
            SwapEnd::WindowChanged
        ));
        let first = first.await.unwrap();
        assert_eq!(first.context_tokens, Some(SMALL));
        assert_eq!(routes.choices_of(PRIMARY).effective(None), LARGE);
        assert_eq!(
            capacity,
            crate::capacity::read_applied(&paths.state).unwrap()
        );
        assert_eq!(routes.swap_check(), SwapCheck::None);
        if matches!(case, Demand::LostSpace | Demand::AfterIdle) {
            dispatch(&first, &routes).await;
        }
        drop(first);
        if case == Demand::AfterIdle {
            let worker = secondary.lock().unwrap().take().unwrap();
            after_idle(&mut controller, &paths, &pressure, &worker).await;
            assert_eq!(launches.load(Ordering::SeqCst), 4);
        } else {
            let again = request(&routes, Some(SMALL)).await.unwrap();
            assert_eq!(again.context_tokens, Some(SMALL));
            let launched = if case == Demand::LostSpace { 3 } else { 2 };
            assert_eq!(launches.load(Ordering::SeqCst), launched);
            if case == Demand::LostSpace {
                dispatch(&again, &routes).await;
            }
            if case == Demand::Exit {
                controller.process().unwrap().force_stop().await.unwrap();
                controller.exited();
                assert!(again.revoked.is_cancelled());
            }
            if matches!(case, Demand::Busy | Demand::LessFree | Demand::LostSpace) {
                pressure.foreign.store(false, Ordering::SeqCst);
                pressure.short.store(false, Ordering::SeqCst);
                let mut watcher = controller.gpu_watch().unwrap();
                watcher.changed().await;
                watcher.changed().await;
            }
            let wanted = (case == Demand::Concurrent).then_some(SMALL);
            let next = request(&routes, wanted);
            // An otherwise eligible promotion can first wait for a fresh
            // read of the other card. Keep the original assignment alive.
            timeout(Duration::from_secs(5), async {
                while routes.swap_check() == SwapCheck::None && !next.is_finished() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the ordinary split must be requested");
            assert!(!next.is_finished());
            assert_eq!(routes.swap_check(), SwapCheck::Waiting);
            if case == Demand::Unsent {
                let guard = again.gate.as_ref().unwrap();
                let ticket = timeout(Duration::from_secs(1), guard.reroute())
                    .await
                    .unwrap();
                assert!(!again.revoked.is_cancelled());
                drop(ticket);
            }
            assert_eq!(again.revoked.is_cancelled(), case == Demand::Exit);
            drop(again);
            assert!(matches!(
                swap(&mut controller, &paths).await,
                SwapEnd::WindowChanged
            ));
            let large = next.await.unwrap();
            assert_eq!(large.context_tokens, Some(wanted.unwrap_or(LARGE)));
            assert_eq!(launches.load(Ordering::SeqCst), launched + 1);
            drop(large);
        }
    }
    finish(controller, &paths, capacity.unwrap(), case).await;
}

async fn grow_cache(
    controller: &mut EngineController,
    paths: &RuntimePaths,
    pressure: &Pressure,
    work: &Path,
) {
    let routes = controller.routes().unwrap();
    let mut watch = controller.gpu_watch().unwrap();
    let reads = || pressure.free_reads.load(Ordering::SeqCst);
    let maximum = || routes.choices_of(PRIMARY).effective(Some(u64::MAX));
    let initial = maximum();
    assert_eq!(initial, 722_688);
    assert_eq!(routes.choices_of(PRIMARY).effective(None), LARGE);
    assert_eq!(routes.swap_check(), SwapCheck::None);

    // A fresh snapshot must actually show more room. Neither an unchanged
    // reading nor missing telemetry justifies retiring the existing worker.
    let before = reads();
    watch.check_growth_now().await;
    assert!(reads() > before);
    assert_eq!(routes.swap_check(), SwapCheck::None);
    pressure.all_free.store(true, Ordering::SeqCst);
    pressure.unreadable.store(true, Ordering::SeqCst);
    let before = reads();
    watch.check_growth_now().await;
    assert!(reads() > before);
    assert_eq!(routes.swap_check(), SwapCheck::None);

    // The answer to an earlier observation must not evict a new assignment.
    pressure.unreadable.store(false, Ordering::SeqCst);
    watch.start_growth_check().await;
    let held = request(&routes, None).await.unwrap();
    assert_eq!(held.context_tokens, Some(LARGE));
    assert_eq!(held.context_limit, Some(initial));
    assert_eq!(routes.requested_activity().0, (0, 1));
    watch.changed().await;
    assert_eq!(routes.swap_check(), SwapCheck::None);
    let before = reads();
    watch.check_growth_now().await;
    assert_eq!(reads(), before);
    assert!(!held.revoked.is_cancelled());

    // Use the fixture listener and wait for the idle unload. A warm
    // model should retain its cache even once the route goes away.
    dispatch(&held, &routes).await;
    drop(held);
    assert_eq!(routes.resident().as_deref(), Some(PRIMARY));
    watch.check_growth_now().await;
    assert_eq!(routes.swap_check(), SwapCheck::None);
    while !work.join("unloads").exists() || routes.resident().is_some() {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let before = reads();
    watch.check_growth_now().await;
    assert!(reads() > before);
    assert_eq!(maximum(), initial);
    // Space can disappear after a successful observation, before the
    // controller reaches the drain. Keep the healthy worker in place.
    pressure.all_free.store(false, Ordering::SeqCst);
    assert!(matches!(swap(controller, paths).await, SwapEnd::Unchanged));
    assert_eq!(routes.swap_check(), SwapCheck::None);
    assert_eq!(maximum(), initial);
    pressure.all_free.store(true, Ordering::SeqCst);
    watch.check_growth_now().await;
    pressure.fail_inventory.store(true, Ordering::SeqCst);
    assert!(matches!(swap(controller, paths).await, SwapEnd::Unchanged));
    assert!(!pressure.fail_inventory.load(Ordering::SeqCst));
    assert_eq!(routes.swap_check(), SwapCheck::None);
    watch.check_growth_now().await;
    pressure.mismatched_driver.store(true, Ordering::SeqCst);
    assert!(matches!(swap(controller, paths).await, SwapEnd::Unchanged));
    assert!(!pressure.mismatched_driver.load(Ordering::SeqCst));
    assert_eq!(routes.swap_check(), SwapCheck::None);

    // A new chat can arrive while the final driver read is in flight.
    // Serve it on the existing generation instead of making it reload.
    watch.check_growth_now().await;
    let (started, read) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    *pressure.on_devices.lock().unwrap() = Some(Box::new(move || {
        started.send(()).unwrap();
        resume.blocking_recv().unwrap();
    }));
    let mut transition = Box::pin(swap(controller, paths));
    tokio::select! {
        biased;
        Ok(()) = read => {}
        _ = &mut transition => panic!("did not recheck devices"),
    }
    let mut chat = Box::pin(routes.route_model(SessionId::new(), None, false, PRIMARY, None));
    mixed::pending(&mut chat).await;
    assert_eq!(routes.requested_activity().0, (0, 1));
    release.send(()).unwrap();
    assert!(matches!(transition.await, SwapEnd::Unchanged));
    let admitted = chat.await.unwrap();
    assert_eq!(admitted.context_limit, Some(initial));
    drop(admitted);
    assert_eq!(routes.swap_check(), SwapCheck::None);
    watch.check_growth_now().await;
    assert!(matches!(swap(controller, paths).await, SwapEnd::Swapped));
    let expanded = maximum();
    assert!(expanded > initial);
    assert_eq!(routes.choices_of(PRIMARY).effective(None), LARGE);
    let route = request(&routes, Some(expanded)).await.unwrap();
    assert_eq!(route.context_tokens, Some(expanded));
    drop(route);

    // With the largest pool already published, polling must stop.
    let before = reads();
    watch.check_growth_now().await;
    assert_eq!(reads(), before);
    assert_eq!(routes.swap_check(), SwapCheck::None);
}

#[tokio::test]
async fn a_cold_worker_regains_a_larger_cache_without_adding_slots() {
    timeout(Duration::from_secs(25), switches(Demand::Growth))
        .await
        .unwrap();
}

async fn finish(
    mut controller: EngineController,
    paths: &RuntimePaths,
    expected: crate::capacity::AppliedCapacity,
    case: Demand,
) {
    // Reloading the ordinary router records its new activation time.
    // Growing a shared cache also changes the exact preset, independently
    // of the unchanged per-chat measurement.
    let mut restored = crate::capacity::read_applied(&paths.state)
        .unwrap()
        .unwrap();
    if matches!(case, Demand::Edited | Demand::SkippedBudget) {
        assert_eq!(expected.gpus, [FIRST, SECOND]);
        assert_eq!(restored.gpus, [FIRST]);
        assert_eq!(restored.context_tokens, SMALL);
        assert_eq!(restored.model, expected.model);
    } else {
        restored.applied_at_ms = expected.applied_at_ms;
        if case == Demand::Growth {
            let old = expected.worker.as_ref().unwrap();
            let new = restored.worker.as_mut().unwrap();
            assert_eq!(old.layout, Layout::Shared);
            assert_eq!(old.sequences, 5);
            assert!(old.pool_tokens > expected.context_tokens);
            assert!(old.allocation_digest.is_none());
            assert!(new.pool_tokens > old.pool_tokens);
            assert_ne!(new.preset_digest, old.preset_digest);
            new.pool_tokens = old.pool_tokens;
            new.preset_digest.clone_from(&old.preset_digest);
        }
        assert_eq!(restored, expected);
    }
    controller
        .command(paths, EngineCommand::Stop { force: true })
        .await
        .unwrap();
}

#[tokio::test]
async fn cold_small_requests_reuse_the_secondary_until_larger_demand() {
    timeout(Duration::from_secs(25), switches(Demand::Larger))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_contending_small_chat_restores_the_split_once() {
    timeout(Duration::from_secs(25), switches(Demand::Concurrent))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_foreign_compute_job_disqualifies_the_secondary() {
    timeout(Duration::from_secs(25), switches(Demand::Busy))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_small_chat_can_use_the_primary_if_only_it_has_room() {
    timeout(Duration::from_secs(25), switches(Demand::LessFree))
        .await
        .unwrap();
}

#[tokio::test]
async fn driver_index_breaks_ties_independently_of_inventory_order() {
    timeout(Duration::from_secs(25), switches(Demand::Reverse))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_missed_optional_placement_serves_the_original_ticket() {
    timeout(Duration::from_secs(25), switches(Demand::Failed))
        .await
        .unwrap();
}

#[tokio::test]
async fn cancelling_before_placement_leaves_the_router_untouched() {
    timeout(Duration::from_secs(25), switches(Demand::Cancel))
        .await
        .unwrap();
}

#[tokio::test]
async fn simultaneous_small_chats_start_on_the_split() {
    timeout(Duration::from_secs(25), switches(Demand::Simultaneous))
        .await
        .unwrap();
}

#[tokio::test]
async fn cancellation_during_launch_restores_the_ordinary_router() {
    timeout(Duration::from_secs(25), switches(Demand::CancelLaunch))
        .await
        .unwrap();
}

#[tokio::test]
async fn unexpected_single_exit_reopens_the_ordinary_queue() {
    timeout(Duration::from_secs(25), switches(Demand::Exit))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_capped_secondary_can_yield_to_an_uncapped_primary() {
    timeout(Duration::from_secs(25), switches(Demand::Capped))
        .await
        .unwrap();
}

#[tokio::test]
async fn duplicate_usage_does_not_authorize_a_device() {
    timeout(Duration::from_secs(25), switches(Demand::Duplicate))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_card_that_loses_space_during_startup_is_never_published() {
    timeout(Duration::from_secs(25), switches(Demand::LostSpace))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_saved_change_during_launch_restores_only_the_remaining_card_without_a_watcher() {
    timeout(Duration::from_secs(25), switches(Demand::Edited))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_preempted_inventory_read_keeps_the_original_small_request() {
    timeout(Duration::from_secs(25), switches(Demand::Preempted))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_foreign_job_after_idle_unload_moves_the_unsent_ticket_to_the_free_card() {
    timeout(Duration::from_secs(30), switches(Demand::AfterIdle))
        .await
        .unwrap();
}

#[tokio::test]
async fn promotion_hands_an_unsent_route_a_priority_ticket_without_revocation() {
    timeout(Duration::from_secs(25), switches(Demand::Unsent))
        .await
        .unwrap();
}

#[tokio::test]
async fn concurrent_small_chats_share_a_free_card_while_another_program_blocks_the_split() {
    timeout(Duration::from_secs(30), switches(Demand::Sharing))
        .await
        .unwrap();
}

#[tokio::test]
async fn five_chats_fill_four_copies_and_the_next_free_worker_serves_overflow() {
    timeout(Duration::from_secs(35), async {
        let root = tempfile::tempdir().unwrap();
        let (mut plan, paths) = fixture(root.path());
        let mut host = (plan.host)();
        let PlatformFacts::Linux(linux) = &mut host.platform else {
            unreachable!()
        };
        let mut inventory = two_rtx_4090s();
        for id in [
            "GPU-33333333-3333-3333-3333-333333333333",
            "GPU-44444444-4444-4444-4444-444444444444",
        ] {
            let mut device = inventory.devices[0].clone();
            device.uuid = id.into();
            inventory.devices.push(device);
            let mut card = linux.gpus[0].clone();
            card.uuid = Some(id.into());
            linux.gpus.push(card);
        }
        // Synthetic cards with room for a full independent 256K window.
        // Keep the ordinary catalog larger so the later request must drain.
        for (i, device) in inventory.devices.iter_mut().enumerate() {
            device.memory_total_mib = Some(48 * 1024);
            inventory
                .details
                .as_mut()
                .unwrap()
                .push(indexed(&device.uuid, i as u32));
            inventory.free.push(GpuFreeMemory {
                uuid: device.uuid.clone(),
                free_mib: Some(47 * 1024),
            });
        }
        plan = plan
            .with_host(Arc::new(move || host.clone()))
            .with_inventory(Arc::new(inventory));
        plan.copy_runtime = Some(private(root.path().join("copies")));
        let source = root.path().to_owned();
        plan.launch = Some(Arc::new(move |first, others, stores, layout| {
            let runtime = private(source.join(quip_types::CommandId::new().to_string()));
            Box::pin(launch_fixture_worker(
                first, others, stores, runtime, layout,
            ))
        }));
        let (mut controller, _) =
            EngineController::initialize(&paths, Some(EnginePlan::Llama(plan)), None)
                .await
                .unwrap();
        let routes = controller.routes().unwrap();
        let initial = routes.choices_of(PRIMARY).effective(None);
        assert!(initial >= LARGE);
        let mut requests = Vec::new();
        for _ in 0..5 {
            requests.push(request(&routes, Some(LARGE)));
            tokio::task::yield_now().await;
        }
        assert!(matches!(
            swap(&mut controller, &paths).await,
            SwapEnd::WindowChanged
        ));
        let overflow = requests.pop().unwrap();
        let mut held: Vec<InferenceRoute> = Vec::new();
        for pending in requests {
            let route = pending.await.unwrap();
            assert_eq!(route.context_tokens, Some(LARGE));
            assert!(held.iter().all(|r| !Arc::ptr_eq(&r.permit, &route.permit)));
            assert_eq!(
                route.gate.as_ref().unwrap().hardware(),
                quip_types::GenerationHardware::rtx_4090(1)
            );
            held.push(route);
        }
        assert_eq!(routes.agent_sequences(), 4);
        let load = routes.child_load(PRIMARY).unwrap();
        assert_eq!(load.current_copy_window_tokens, Some(LARGE));
        assert_eq!(load.chats_at_once, 4);
        assert_eq!(
            load.request_plan(),
            Some(quip_types::RequestPlan::Copies {
                requests: 4,
                tokens: LARGE
            })
        );
        let parent = held[0].permit.clone().try_acquire_owned().unwrap();
        assert_eq!(routes.independent_child_room(PRIMARY, LARGE), Some((0, 0)));
        assert_eq!(routes.independent_child_room(PRIMARY, LARGE + 1), None);
        assert_eq!(routes.independent_child_room("not-installed", LARGE), None);
        assert_eq!(routes.choices_of(PRIMARY).effective(None), initial);
        assert!(!overflow.is_finished());
        // A cancellation releases the actual worker even if the route
        // never started its HTTP request. Older tickets keep priority.
        let younger = request(&routes, Some(SMALL));
        tokio::task::yield_now().await;
        let permit = held.remove(2).permit;
        let next = overflow.await.unwrap();
        assert!(Arc::ptr_eq(&permit, &next.permit));
        assert!(!younger.is_finished());
        drop(next);
        let last = younger.await.unwrap();
        assert_eq!(last.context_tokens, Some(SMALL));
        assert!(Arc::ptr_eq(&permit, &last.permit));
        drop(last);
        assert_eq!(routes.independent_child_room(PRIMARY, LARGE), Some((1, 2)));
        drop(parent);
        drop(held);
        controller
            .command(&paths, EngineCommand::Stop { force: false })
            .await
            .unwrap();
    })
    .await
    .unwrap();
}
