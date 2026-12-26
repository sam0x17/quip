//! Retire a managed two-slot process, serve on one slot through the
//! cooldown and recheck approval on the next drained request boundary.

use super::*;
use crate::{
    capacity::{ReceiptLookup, read_receipt},
    engine::llama::tests::linux::launch_fixture_worker,
};
use std::os::unix::fs::DirBuilderExt;
use tokio::time::{sleep_until, timeout};

const PRIMARY: &str = "qwen4-abliterated";
const OTHER: &str = "qwen4-standard";

async fn pending<T>(future: &mut (impl Future<Output = T> + Unpin)) {
    tokio::select! {
        biased;
        _ = future => panic!("unexpectedly ready"),
        () = std::future::ready(()) => {}
    }
}

fn generation(controller: &mut EngineController, paired: bool) -> u32 {
    let ManagedEngine::Llama(process) = controller.process().unwrap() else {
        unreachable!()
    };
    assert_eq!(process.fixed_pools().count(), usize::from(paired));
    assert_eq!(
        process.launched_on.as_ref().unwrap().reviewed.is_some(),
        paired
    );
    process.pid()
}

async fn swap(controller: &mut EngineController, paths: &RuntimePaths, old: u32) {
    assert_eq!(controller.routes().unwrap().swap_check(), SwapCheck::Due);
    controller.begin_swap();
    let result = controller.swap_inventory(paths).await;
    controller.ended_swap();
    assert!(matches!(result.unwrap(), SwapEnd::Swapped));
    assert!(!Path::new(&format!("/proc/{old}")).exists());
}

async fn exercise(approve_again: bool) {
    let root = tempfile::tempdir().unwrap();
    let launches = Arc::new(Mutex::new(Vec::new()));
    let root_dir = root.path().canonicalize().unwrap();
    let (plan, paths, receipt) = ManagedLlamaPlan::pair_for_controller(
        &root_dir,
        OTHER,
        Arc::new({
            let launches = launches.clone();
            let root = root_dir.clone();
            move |first, others, stores, layout| {
                assert_eq!(
                    (first.context_tokens, first.output_tokens),
                    (262_144, 32_768)
                );
                assert_eq!(others.len(), 1);
                let mut log = launches.lock().unwrap();
                let runtime = root.join(format!("runtime-{}", log.len()));
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&runtime)
                    .unwrap();
                log.push(layout.sequences());
                Box::pin(launch_fixture_worker(
                    first, others, stores, runtime, layout,
                ))
            }
        }),
    );
    let (mut controller, _) =
        EngineController::initialize(&paths, Some(EnginePlan::Llama(plan)), None)
            .await
            .unwrap();
    let routes = controller.routes().unwrap();
    let first = generation(&mut controller, true);
    assert_eq!(routes.swap_check(), SwapCheck::None);

    // Hold a real engine lease and a chat permit for the companion.
    // Only the unsent assignments poll reroute, as in the executor.
    let active = routes
        .route_model(SessionId::new(), Some(RunId::new()), false, OTHER, None)
        .await
        .unwrap();
    let lease = active.gate.as_ref().unwrap().acquire().unwrap();
    let permit = active.permit.acquire().await.unwrap();
    let revoked = active.revoked.clone();
    let session = SessionId::new();
    let run = Some(RunId::new());
    let queued = routes
        .route_model(session, run, false, OTHER, None)
        .await
        .unwrap();
    let gate = queued.gate.as_ref().unwrap();
    let queued_lease = gate.acquire().unwrap();
    let mut waiting = Box::pin(queued.permit.acquire());
    pending(&mut waiting).await;
    let mut redirect = gate.reroute();
    pending(&mut redirect).await;
    let primary_session = SessionId::new();
    let primary_run = Some(RunId::new());
    let unsent = routes
        .route_model(primary_session, primary_run, false, PRIMARY, None)
        .await
        .unwrap();
    let fixed = unsent.gate.as_ref().unwrap();
    let unsent_lease = fixed.acquire().unwrap();
    assert!(fixed.reassign_before_send().is_none());
    assert_eq!(routes.local_activity(), (1, 2));

    let ManagedEngine::Llama(process) = controller.process().unwrap() else {
        unreachable!()
    };
    process.fixed_pools().next().unwrap().reject_for_test();
    // The later, explicitly refused assignment returns first. A newcomer
    // reaches the route queue before either prior owner can get back.
    assert!(fixed.check_dispatch().await.is_err());
    let fixed_ticket = fixed.reassign_before_send().unwrap();
    drop((unsent_lease, unsent));
    let ticket = redirect.await;
    pending(&mut waiting).await;
    drop(waiting);
    drop((queued_lease, queued));

    let mut newcomer = Box::pin(routes.route_model(SessionId::new(), None, false, OTHER, None));
    let mut primary =
        Box::pin(routes.route_model(primary_session, primary_run, false, PRIMARY, None));
    let mut other = Box::pin(routes.route_model(session, run, false, OTHER, None));
    pending(&mut newcomer).await;
    pending(&mut primary).await;
    pending(&mut other).await;
    assert_eq!(routes.local_activity(), (1, 0));
    assert_eq!(routes.swap_check(), SwapCheck::Waiting);
    assert!(!revoked.is_cancelled());
    assert!(
        active
            .gate
            .as_ref()
            .unwrap()
            .reassign_before_send()
            .is_none()
    );
    assert_eq!(generation(&mut controller, true), first);
    drop((permit, lease));
    drop(active);

    swap(&mut controller, &paths, first).await;
    assert!(revoked.is_cancelled());
    let solo = generation(&mut controller, false);
    let deadline = routes.gpus.retry_pair().unwrap();
    assert!(deadline > Instant::now());
    assert_eq!(routes.swap_check(), SwapCheck::Waiting);
    pending(&mut newcomer).await;
    pending(&mut primary).await;
    let other = other.await.unwrap();
    drop(ticket);
    pending(&mut newcomer).await;
    let primary = primary.await.unwrap();
    drop(fixed_ticket);
    drop(newcomer.await.unwrap());
    assert_eq!(routes.local_activity(), (0, 2));
    for route in [&other, &primary] {
        assert_eq!(route.context_tokens, Some(262_144));
        assert!(!route.revoked.is_cancelled());
        assert!(route.gate.as_ref().unwrap().pool().is_none());
    }
    drop(other);
    let lease = primary.gate.as_ref().unwrap().acquire().unwrap();
    let permit = primary.permit.acquire().await.unwrap();
    if !approve_again {
        let stem = crate::capacity::profile_file_stem("llama.cpp", PRIMARY);
        std::fs::remove_file(paths.state.join(format!("capacity/pair-{stem}-0.json"))).unwrap();
    }
    // Keep one active request and two unsent waiters right through
    // the cooldown. A gap in incoming traffic must not be required.
    let waiting_owners = [
        (SessionId::new(), Some(RunId::new())),
        (SessionId::new(), Some(RunId::new())),
    ];
    let queued = async |owner: (SessionId, Option<RunId>)| {
        routes
            .route_model(owner.0, owner.1, false, PRIMARY, None)
            .await
            .unwrap()
    };
    let first_waiter = queued(waiting_owners[0]).await;
    let second_waiter = queued(waiting_owners[1]).await;
    let mut old = first_waiter.gate.as_ref().unwrap().reroute();
    let mut young = second_waiter.gate.as_ref().unwrap().reroute();
    pending(&mut old).await;
    pending(&mut young).await;
    assert_eq!(routes.local_activity(), (1, 2));
    sleep_until(deadline).await;
    // They can wake in either order. Prioritize the earlier assignment.
    let young_ticket = timeout(Duration::from_secs(2), young).await.unwrap();
    let old_ticket = timeout(Duration::from_secs(2), old).await.unwrap();
    drop((first_waiter, second_waiter));
    let mut next = Box::pin(queued(waiting_owners[0]));
    let mut later = Box::pin(queued(waiting_owners[1]));
    let mut incoming = Box::pin(queued((SessionId::new(), Some(RunId::new()))));
    pending(&mut incoming).await;
    pending(&mut later).await;
    pending(&mut next).await;
    assert_eq!(routes.local_activity(), (1, 0));
    assert_eq!(routes.swap_check(), SwapCheck::Waiting);
    controller.begin_swap();
    let result = controller.swap_inventory(&paths).await;
    controller.ended_swap();
    assert!(matches!(result.unwrap(), SwapEnd::Unchanged));
    assert!(!primary.revoked.is_cancelled());
    assert_eq!(generation(&mut controller, false), solo);
    drop((permit, lease));
    drop(primary);
    // The backend may still be busy after the last assignment left.
    // A deferred stop must honor the standard retry delay as well.
    let ManagedEngine::Llama(process) = controller.process().unwrap() else {
        unreachable!()
    };
    let backend = process.gate().acquire().unwrap();
    assert_eq!(routes.swap_check(), SwapCheck::Due);
    controller.begin_swap();
    let result = controller.swap_inventory(&paths).await.unwrap();
    controller.ended_swap();
    assert!(matches!(result, SwapEnd::Deferred));
    drop(backend);
    assert_eq!(routes.swap_check(), SwapCheck::Waiting);
    controller.refresh_inventory(&paths).await;
    assert_eq!(routes.swap_check(), SwapCheck::Waiting);
    let retry = routes.inventory().retry_at.unwrap();
    // A busy backend defers the swap, so keep serving on the same
    // verified solo worker, in arrival order, during the new cooldown.
    let sent = timeout(Duration::from_secs(2), &mut next).await.unwrap();
    assert_eq!(sent.context_tokens, Some(262_144));
    assert!(sent.gate.as_ref().unwrap().pool().is_none());
    pending(&mut later).await;
    drop(old_ticket);
    let second = timeout(Duration::from_secs(2), &mut later).await.unwrap();
    pending(&mut incoming).await;
    drop(young_ticket);
    drop((sent, second));
    sleep_until(retry).await;
    pending(&mut incoming).await;
    assert_eq!(routes.local_activity(), (0, 0));

    swap(&mut controller, &paths, solo).await;
    generation(&mut controller, approve_again);
    let assigned = timeout(Duration::from_secs(2), incoming).await.unwrap();
    assert_eq!(assigned.context_tokens, Some(262_144));
    assert_eq!(
        assigned.gate.as_ref().unwrap().pool().is_some(),
        approve_again
    );
    drop(assigned);
    assert_eq!(
        *launches.lock().unwrap(),
        [2, 1, if approve_again { 2 } else { 1 }]
    );
    assert!(routes.gpus.retry_pair().is_none());
    assert_eq!(routes.swap_check(), SwapCheck::None);
    for model in [PRIMARY, OTHER] {
        let route = routes
            .route_model(SessionId::new(), None, false, model, None)
            .await
            .unwrap();
        assert_eq!(route.context_tokens, Some(262_144));
        assert_eq!(
            route.gate.as_ref().unwrap().pool().is_some(),
            approve_again && model == PRIMARY
        );
    }
    assert_eq!(
        read_receipt(&paths.state, &receipt.profile),
        ReceiptLookup::Matched(receipt)
    );
    controller
        .command(&paths, EngineCommand::Stop { force: false })
        .await
        .unwrap();
    assert!(!routes.is_available());
}

#[tokio::test]
async fn only_unsent_routes_move_and_a_drained_worker_rechecks_approval() {
    timeout(Duration::from_secs(75), async {
        tokio::join!(exercise(false), exercise(true));
    })
    .await
    .unwrap();
}

async fn preempt(rollback: bool) {
    use crate::engine::llama::LlamaError;
    use std::sync::OnceLock;
    let root = tempfile::tempdir().unwrap();
    let runtime_root = root.path().canonicalize().unwrap();
    let stop = Arc::new(OnceLock::<Arc<EngineRoutes>>::new());
    let last = Arc::new(OnceLock::new());
    let (plan, paths, _) = ManagedLlamaPlan::pair_for_controller(
        &runtime_root,
        OTHER,
        Arc::new({
            let root = runtime_root.clone();
            let stop = stop.clone();
            let last = last.clone();
            let fail = AtomicBool::new(rollback);
            move |first, others, stores, layout| {
                let routes = stop.get().cloned();
                if routes.is_some() && fail.swap(false, Ordering::AcqRel) {
                    return Box::pin(async { Err(LlamaError::StartupExit) });
                }
                let runtime = root.join(if routes.is_some() { "next" } else { "first" });
                let last = last.clone();
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&runtime)
                    .unwrap();
                Box::pin(async move {
                    let engine =
                        launch_fixture_worker(first, others, stores, runtime, layout).await?;
                    if let Some(routes) = routes {
                        // The previous process is gone. The replacement is
                        // still private when a concurrent stop is accepted.
                        assert!(!routes.is_available());
                        assert!(routes.stop_swap());
                        last.set(engine.pid()).unwrap();
                    }
                    Ok(engine)
                })
            }
        }),
    );
    let (mut controller, _) =
        EngineController::initialize(&paths, Some(EnginePlan::Llama(plan)), None)
            .await
            .unwrap();
    let routes = controller.routes().unwrap();
    assert!(stop.set(routes.clone()).is_ok());
    let ManagedEngine::Llama(process) = controller.process().unwrap() else {
        unreachable!()
    };
    process.fixed_pools().next().unwrap().reject_for_test();
    assert_eq!(routes.swap_check(), SwapCheck::Due);
    controller.begin_swap();
    let result = controller.swap_inventory(&paths).await.unwrap();
    controller.ended_swap();
    let pid = last.get().unwrap();
    let observed = (
        controller.has_process(),
        routes.is_available(),
        controller.needs_relaunch(),
        Path::new(&format!("/proc/{pid}")).exists(),
    );
    if controller.has_process() {
        controller
            .command(&paths, EngineCommand::Stop { force: false })
            .await
            .unwrap();
    }
    assert_eq!(observed, (false, false, true, false), "{result:?}");
    assert!(matches!(result, SwapEnd::Stopped));
}

#[tokio::test]
async fn a_stop_during_replacement_preempts_publication() {
    timeout(Duration::from_secs(30), preempt(false))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_stop_during_rollback_preempts_publication() {
    timeout(Duration::from_secs(30), preempt(true))
        .await
        .unwrap();
}

type Workers = Arc<Mutex<Vec<(u8, u32)>>>;

async fn paired(
    dir: &Path,
    workers: Workers,
) -> (
    EngineController,
    RuntimePaths,
    crate::capacity::CapacityReceipt,
) {
    let (plan, paths, receipt) = ManagedLlamaPlan::pair_for_controller(
        dir,
        OTHER,
        Arc::new({
            let root = dir.to_owned();
            move |first, others, stores, layout| {
                let workers = workers.clone();
                let runtime = {
                    let log = workers.lock().unwrap();
                    if let Some((_, pid)) = log.last() {
                        assert!(!Path::new(&format!("/proc/{pid}")).exists());
                    }
                    root.join(format!("pair-{}", log.len()))
                };
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&runtime)
                    .unwrap();
                Box::pin(async move {
                    let worker =
                        launch_fixture_worker(first, others, stores, runtime, layout).await?;
                    workers
                        .lock()
                        .unwrap()
                        .push((layout.sequences(), worker.pid()));
                    Ok(worker)
                })
            }
        }),
    );
    let (controller, _) = EngineController::initialize(&paths, Some(EnginePlan::Llama(plan)), None)
        .await
        .unwrap();
    (controller, paths, receipt)
}

#[tokio::test]
async fn a_late_receipt_or_revocation_reaps_the_unpublished_generation() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().canonicalize().unwrap();
    let (mut controller, paths, receipt) = paired(&dir, Workers::default()).await;
    let routes = controller.routes().unwrap();
    controller
        .command(&paths, EngineCommand::Stop { force: false })
        .await
        .unwrap();
    let last = crate::capacity::read_applied(&paths.state).unwrap();
    let managed = controller.managed.as_mut().unwrap();
    for action in 0..4 {
        let (config, worker) = managed
            .launch_selected_inventory(&paths, None, None)
            .await
            .unwrap();
        managed.process = Some(worker);
        let Some(ManagedEngine::Llama(process)) = managed.process.as_mut() else {
            unreachable!()
        };
        let pid = process.pid();
        let pending = process.pending_pair.as_mut().unwrap();
        assert_eq!(pending.measurements.len(), 2);
        assert!(pending.review.is_some());
        let mut changed = receipt.clone();
        changed.measured_at_ms += 1;
        if action == 1 {
            // Automatic selection also rejects a stale companion receipt
            // at publication, without an independent replay approval.
            pending.review = None;
            changed.profile = pending.measurements[1].0.profile.clone();
        }
        let mut guard = None;
        match action {
            0 | 1 => {
                crate::capacity::write_receipt(&paths.state, &changed).unwrap();
            }
            2 => {
                guard = Some(crate::capacity::ReceiptGuard::acquire(&paths.state).unwrap());
            }
            _ => {
                let stem = crate::capacity::profile_file_stem("llama.cpp", PRIMARY);
                std::fs::remove_file(paths.state.join(format!("capacity/pair-{stem}-0.json")))
                    .unwrap();
            }
        }
        let result = managed
            .publish_generation(&paths, config, false, false, None)
            .await;
        drop(guard);
        assert!(result.is_err());
        assert!(managed.process.is_none());
        assert!(!routes.is_available());
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
        assert_eq!(crate::capacity::read_applied(&paths.state).unwrap(), last);
        if action <= 1 {
            assert_eq!(
                read_receipt(&paths.state, &changed.profile),
                ReceiptLookup::Matched(changed.clone())
            );
            crate::capacity::restore_receipt(
                &paths.state,
                &changed.profile,
                (action == 0).then_some(&receipt),
            )
            .unwrap();
        }
    }
    controller
        .command(&paths, EngineCommand::Start)
        .await
        .unwrap();
    generation(&mut controller, false);
    controller
        .command(&paths, EngineCommand::Stop { force: false })
        .await
        .unwrap();
}

#[derive(Clone, Copy)]
enum Cancel {
    Neither,
    Window,
    Ordinary,
}

async fn pending_window(cancel: Cancel) {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().canonicalize().unwrap();
    let (mut controller, paths, _) = paired(&dir, Workers::default()).await;
    let routes = controller.routes().unwrap();
    let first = generation(&mut controller, true);
    let session = SessionId::new();
    let run = Some(RunId::new());
    let ordinary = || routes.route_model(session, run, false, PRIMARY, None);
    let assignment = ordinary().await.unwrap();

    // Hold the real window queue head while its dedicated profile waits
    // for the older, still unsent assignment to release the pair.
    let head = routes.windows.enter().await;
    let window = routes.windows.request(
        SessionId::new(),
        Some(RunId::new()),
        false,
        PRIMARY,
        routes.removals.claim(PRIMARY),
    );
    let ManagedEngine::Llama(process) = controller.process().unwrap() else {
        unreachable!()
    };
    process.fixed_pools().next().unwrap().reject_for_test();
    let ticket = assignment.gate.as_ref().unwrap().reroute().await;
    assert_eq!(routes.swap_check(), SwapCheck::Waiting);
    drop(assignment);
    let mut retry = Box::pin(ordinary());
    pending(&mut retry).await;

    let window = if matches!(cancel, Cancel::Window) {
        drop((window, head));
        None
    } else {
        Some((window, head))
    };
    if matches!(cancel, Cancel::Ordinary) {
        drop((retry, ticket));
    } else {
        assert_eq!(routes.local_activity(), (0, 0));
        swap(&mut controller, &paths, first).await;
        generation(&mut controller, false);
        let route = retry.await.unwrap();
        drop(ticket);
        assert_eq!(route.context_tokens, Some(262_144));
        assert_eq!(routes.swap_check(), SwapCheck::Waiting);
        drop(route);
    }
    assert!(!routes.gpus.has_tickets());
    if let Some((window, head)) = window {
        // The fixture lacks a dedicated measurement. Reach the normal
        // validation refusal instead of hanging or losing the request.
        assert_eq!(routes.swap_check(), SwapCheck::Due);
        controller.begin_swap();
        let result = controller.swap_inventory(&paths).await;
        controller.ended_swap();
        assert!(matches!(result.unwrap(), SwapEnd::Unchanged));
        assert!(matches!(window.await.unwrap(), Routing::Blocked(_)));
        drop(head);
    }
    if matches!(cancel, Cancel::Ordinary) {
        swap(&mut controller, &paths, first).await;
    }
    assert_eq!(routes.window_check(), None);
    controller
        .command(&paths, EngineCommand::Stop { force: false })
        .await
        .unwrap();
}

#[tokio::test]
async fn retirement_precedes_later_window_unless_the_older_request_leaves() {
    timeout(Duration::from_secs(20), async {
        for cancel in [Cancel::Neither, Cancel::Ordinary, Cancel::Window] {
            pending_window(cancel).await;
        }
    })
    .await
    .unwrap();
}

async fn retire_pair(controller: &mut EngineController, paths: &RuntimePaths) -> u32 {
    let first = generation(controller, true);
    let ManagedEngine::Llama(process) = controller.process().unwrap() else {
        unreachable!()
    };
    process.fixed_pools().next().unwrap().reject_for_test();
    swap(controller, paths, first).await;
    generation(controller, false)
}

#[tokio::test]
async fn retirement_does_not_wait_for_a_smaller_pools_growth_timer() {
    timeout(Duration::from_secs(20), async {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().canonicalize().unwrap();
        let (mut controller, paths, _) = paired(&dir, Workers::default()).await;
        let routes = controller.routes().unwrap();
        routes.gpus.constrain_for_test();
        let growth = routes.gpus.retry_pair().unwrap();
        assert_eq!(routes.swap_check(), SwapCheck::Waiting);
        let first = generation(&mut controller, true);
        let ManagedEngine::Llama(process) = controller.process().unwrap() else {
            unreachable!()
        };
        process.fixed_pools().next().unwrap().reject_for_test();
        assert_eq!(routes.swap_check(), SwapCheck::Due);
        routes.inventory().retry_at = Some(growth);
        assert_eq!(routes.swap_check(), SwapCheck::Waiting);
        assert!(!routes.swap_wanted());
        routes.inventory().retry_at = None;
        swap(&mut controller, &paths, first).await;
        assert!(growth > Instant::now());
        generation(&mut controller, false);
        controller
            .command(&paths, EngineCommand::Stop { force: false })
            .await
            .unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_failed_retirement_waits_before_rechecking_the_same_worker() {
    timeout(Duration::from_secs(20), async {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().canonicalize().unwrap();
        let (mut controller, paths, _) = paired(&dir, Workers::default()).await;
        let routes = controller.routes().unwrap();
        let first = generation(&mut controller, true);
        let ManagedEngine::Llama(process) = controller.process().unwrap() else {
            unreachable!()
        };
        process.fixed_pools().next().unwrap().reject_for_test();
        let mut waiting =
            Box::pin(routes.route_model(SessionId::new(), None, false, PRIMARY, None));
        pending(&mut waiting).await;
        let cwd = std::fs::canonicalize(format!("/proc/{first}/cwd")).unwrap();
        assert!(cwd.starts_with(&dir));
        let state = cwd.join("model-state");
        std::fs::write(&state, "invalid").unwrap();
        assert_eq!(routes.swap_check(), SwapCheck::Due);
        let before = Instant::now();
        controller.begin_swap();
        let result = controller.swap_inventory(&paths).await;
        controller.ended_swap();
        assert!(result.is_err());
        assert_eq!(routes.swap_check(), SwapCheck::Waiting);
        let retry = routes.inventory().retry_at.unwrap();
        assert!(retry >= before + SWAP_RETRY);
        assert_eq!(generation(&mut controller, true), first);
        std::fs::remove_file(state).unwrap();
        pending(&mut waiting).await;
        sleep_until(retry).await;
        pending(&mut waiting).await;
        // The full service interval must remain when startup finishes.
        let published = Arc::new(std::sync::OnceLock::new());
        let clock = published.clone();
        let record = Box::new(move || clock.set(Instant::now()).unwrap());
        BEFORE_PUBLISH
            .scope(record, swap(&mut controller, &paths, first))
            .await;
        assert!(
            routes.gpus.retry_pair().unwrap()
                >= *published.get().unwrap() + Duration::from_secs(30)
        );
        let new = waiting.await.unwrap();
        assert_eq!(new.context_tokens, Some(262_144));
        assert_ne!(generation(&mut controller, false), first);
        drop(new);
        controller
            .command(&paths, EngineCommand::Stop { force: false })
            .await
            .unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn deferring_a_stop_does_not_extend_a_launch_refusal() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().canonicalize().unwrap();
    let (mut controller, paths, _) = paired(&dir, Workers::default()).await;
    let routes = controller.routes().unwrap();
    let mut added = routes.capacity().models[0].clone();
    added.id = "new-model".into();
    let model = added.id.clone();
    routes.swap_failed(vec![added.clone()], None, "launch failed".into(), 0);
    let deadline = routes.inventory().retry_at;
    routes.defer_swap("busy".into());
    assert!(routes.refusal(&model).is_some());
    assert_eq!(routes.inventory().retry_at, deadline);
    assert_eq!(routes.inventory().launch_failure(deadline.unwrap()), None);
    routes.inventory().failure_pause = Duration::ZERO;
    routes.swap_failed(vec![added], None, "expired".into(), 1);
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert!(routes.refusal(&model).is_none());
    routes.defer_swap("status unavailable".into());
    assert!(routes.refusal(&model).is_none());
    assert!(routes.waits_for_next(&model));
    assert_eq!(routes.inventory().failures, 2);
    assert_eq!(routes.swap_check(), SwapCheck::Waiting);
    controller
        .command(&paths, EngineCommand::Stop { force: false })
        .await
        .unwrap();
}

async fn recovery_boundary(case: u8) {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().canonicalize().unwrap();
    let (mut controller, paths, _) = paired(&dir, Workers::default()).await;
    let routes = controller.routes().unwrap();
    let solo = retire_pair(&mut controller, &paths).await;
    let route = async |s| {
        routes
            .route_model(s, None, false, PRIMARY, None)
            .await
            .unwrap()
    };
    match case {
        0 => {
            // Emulate preemption between the hold check and the final
            // route construction without relying on a timing race.
            let session = SessionId::new();
            let claim = routes.removals.claim(PRIMARY);
            assert!(routes.single_until().unwrap() > Instant::now());
            routes.gpus.expire_for_test(false);
            let stale = routes
                .route_current(session, None, false, PRIMARY, None, claim)
                .unwrap();
            let ticket = timeout(
                Duration::from_millis(350),
                stale.gate.as_ref().unwrap().reroute(),
            )
            .await
            .expect("expired gate must redirect");
            drop((ticket, stale));
            // A held probe needs existing turns to finish.
            routes.close_dispatch();
            let bypass = route(SessionId::new()).await;
            let mut events = bypass.gate.as_ref().unwrap().reroute();
            pending(&mut events).await;
            drop(events);
            drop(bypass);
            routes.open_dispatch();
        }
        1 => {
            let active = route(SessionId::new()).await;
            let lease = active.gate.as_ref().unwrap().acquire().unwrap();
            let permit = active.permit.acquire().await.unwrap();
            let head = SessionId::new();
            let next = SessionId::new();
            routes.gpus.expire_for_test(false);
            let at = Instant::now() + Duration::from_millis(500);
            routes.inventory().retry_at = Some(at);
            let a = route(head).await;
            let b = route(next).await;
            routes.set_owners(9);
            routes.gpus.expire_for_test(true);
            let mut b_redirect = b.gate.as_ref().unwrap().reroute();
            let mut a_redirect = a.gate.as_ref().unwrap().reroute();
            sleep_until(at).await;
            let young = (&mut b_redirect).await;
            let old = (&mut a_redirect).await;
            drop((a_redirect, b_redirect));
            drop((a, b));
            let mut later = Box::pin(route(next));
            let mut waiting = Box::pin(route(head));
            let mut incoming = Box::pin(route(SessionId::new()));
            pending(&mut later).await;
            pending(&mut incoming).await;
            pending(&mut waiting).await;
            drop((old, waiting));
            pending(&mut later).await;
            assert_eq!(routes.local_activity(), (1, 0));
            assert!(!active.revoked.is_cancelled());
            assert_eq!(routes.gpu_check(), Some(SwapCheck::Waiting));
            drop((lease, permit));
            drop(active);
            assert_eq!(routes.gpu_check(), Some(SwapCheck::Due));
            // Busy device checks yield to solo work until the next retry.
            let ManagedEngine::Llama(process) = controller.process().unwrap() else {
                unreachable!()
            };
            let busy = process.gate().acquire().unwrap();
            controller.begin_swap();
            let end = controller.swap_inventory(&paths).await.unwrap();
            controller.ended_swap();
            assert!(matches!(end, SwapEnd::Deferred));
            drop(busy);
            let granted = later.await;
            let mut unsent = granted.gate.as_ref().unwrap().reroute();
            pending(&mut unsent).await;
            drop(unsent);
            pending(&mut incoming).await;
            drop((granted, young));
            drop(incoming.await);
            sleep_until(routes.gpus.device_retry().unwrap()).await;
            assert_eq!(routes.swap_check(), SwapCheck::Due);
            controller.begin_swap();
            let result = controller.swap_inventory(&paths).await;
            controller.ended_swap();
            assert!(matches!(result.unwrap(), SwapEnd::GpusChanged));
            assert_ne!(generation(&mut controller, true), solo);
            assert!(routes.gpu_check().is_none());
            routes.set_owners(0);
        }
        _ => {
            routes.gpus.expire_for_test(false);
            let mut request = Box::pin(route(SessionId::new()));
            pending(&mut request).await;
            let cwd = std::fs::canonicalize(format!("/proc/{solo}/cwd")).unwrap();
            assert!(cwd.starts_with(&dir));
            let state = cwd.join("model-state");
            for _ in 0..2 {
                std::fs::write(&state, "invalid").unwrap();
                controller.begin_swap();
                let result = controller.swap_inventory(&paths).await;
                controller.ended_swap();
                assert!(result.is_err());
                assert_eq!(
                    routes.swap_check(),
                    SwapCheck::Waiting,
                    "a control error must back off"
                );
                std::fs::remove_file(&state).unwrap();
                let new = (&mut request).await;
                assert_eq!(new.context_tokens, Some(262_144));
                assert_eq!(generation(&mut controller, false), solo);
                drop(new);
                routes.inventory().retry_at = None;
                request = Box::pin(route(SessionId::new()));
                pending(&mut request).await;
            }
        }
    }
    controller
        .command(&paths, EngineCommand::Stop { force: false })
        .await
        .unwrap();
}

#[tokio::test]
async fn recovery_boundary_crossing() {
    timeout(Duration::from_secs(15), recovery_boundary(0))
        .await
        .unwrap();
}
#[tokio::test]
async fn recovery_boundary_pending_gpu() {
    timeout(Duration::from_secs(15), recovery_boundary(1))
        .await
        .unwrap();
}
#[tokio::test]
async fn recovery_boundary_stop_failure() {
    timeout(Duration::from_secs(15), recovery_boundary(2))
        .await
        .unwrap();
}

// Run only during the scoped swap, after startup has verified the workers
// but before the controller accepts them. Other tests can publish freely.
tokio::task_local! {
    static BEFORE_PUBLISH: Box<dyn Fn() + Send + Sync>;
}

pub(super) fn before_publish() {
    let _ = BEFORE_PUBLISH.try_with(|action| action());
}

async fn late_rejection(fail_rollback: bool, excluded: bool) {
    use crate::{
        capacity::{CapacityTarget, host::gpu::tests::FIRST, read_applied, write_receipt},
        settings::{ExecutionSettings, SettingsStore},
    };
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().canonicalize().unwrap();
    let workers = Workers::default();
    let (mut controller, paths, mut changed) = paired(&dir, workers.clone()).await;
    let routes = controller.routes().unwrap();
    retire_pair(&mut controller, &paths).await;
    let original = routes.gpus.ordinary().unwrap();
    let served = routes.served_ids();
    let last = read_applied(&paths.state).unwrap().unwrap();

    // Derive a fresh companion measurement for the *actual* fixture GPUs.
    // Its limit stays at 256K, so only checking launch limits would miss it.
    let store = SettingsStore::open(dir.join("config")).unwrap();
    let mut settings = store.load().unwrap().settings;
    let ExecutionSettings::ManagedLlamaCpp(managed) = &mut settings.execution else {
        unreachable!()
    };
    managed.model = OTHER.into();
    let primary = changed.profile.clone();
    let EnginePlan::Llama(plan) = controller.managed.as_ref().unwrap().plan.as_ref() else {
        unreachable!()
    };
    let devices = plan.read_gpus().await;
    changed.profile = CapacityTarget::for_settings_on(&settings, &devices.host, &devices.facts())
        .unwrap()
        .profile;
    assert_eq!(
        read_receipt(&paths.state, &changed.profile),
        ReceiptLookup::Missing
    );

    // The hold expires between the ordinary admission check and assignment.
    // Deliver wakeups backwards, then race both waiters with a new arrival.
    routes.gpus.expire_for_test(false);
    let assign = |session| {
        routes
            .route_current(
                session,
                None,
                false,
                PRIMARY,
                None,
                routes.removals.claim(PRIMARY),
            )
            .unwrap()
    };
    let (head, next) = (SessionId::new(), SessionId::new());
    let (a, b) = (assign(head), assign(next));
    let young = b.gate.as_ref().unwrap().reroute().await;
    let old = a.gate.as_ref().unwrap().reroute().await;
    drop((a, b));
    let queue = |session| Box::pin(routes.route_model(session, None, false, PRIMARY, None));
    let mut first = queue(head);
    let mut later = queue(next);
    let mut incoming = queue(SessionId::new());
    pending(&mut incoming).await;
    pending(&mut later).await;
    pending(&mut first).await;
    assert_eq!(routes.local_activity(), (0, 0));
    assert_eq!(routes.swap_check(), SwapCheck::Due);

    let action = {
        let state = paths.state.clone();
        let routes = routes.clone();
        let last = last.clone();
        let workers = workers.clone();
        let changed = changed.clone();
        let primary = primary.clone();
        Box::new(move || {
            assert!(!routes.is_available());
            assert_eq!(read_applied(&state).unwrap().unwrap(), last);
            let count = workers.lock().unwrap().len();
            if count == 3 {
                if excluded {
                    let stamp = store.load().unwrap().stamp;
                    store
                        .set(&stamp, "capacity.gpus", Some(&format!(r#"["{FIRST}"]"#)))
                        .unwrap();
                }
                write_receipt(&state, &changed).unwrap();
                if fail_rollback {
                    // The rollback can recover the primary from history.
                    // The restored digest no longer qualifies for a pair.
                    crate::capacity::restore_receipt(&state, &primary, None).unwrap();
                }
            } else {
                assert_eq!(count, 4);
                assert_eq!(
                    read_receipt(&state, &changed.profile),
                    ReceiptLookup::Matched(changed.clone())
                );
                if fail_rollback {
                    assert_eq!(read_receipt(&state, &primary), ReceiptLookup::Missing);
                    let mut newer = changed.clone();
                    newer.measured_at_ms += 1;
                    write_receipt(&state, &newer).unwrap();
                }
            }
        })
    };
    controller.begin_swap();
    let began = Instant::now();
    let result = BEFORE_PUBLISH
        .scope(action, controller.swap_inventory(&paths))
        .await;
    controller.ended_swap();

    assert!(!controller.needs_relaunch());
    if excluded {
        assert!(result.unwrap_err().to_string().contains("GPU limits"));
        assert!(!controller.has_process());
        assert!(!routes.is_available());
        assert!(routes.gpus.retry_pair().is_none());
        assert_eq!(read_applied(&paths.state).unwrap().unwrap(), last);
        assert!(first.await.is_none());
        assert!(later.await.is_none());
        assert!(incoming.await.is_none());
        drop((old, young));
    } else if fail_rollback {
        assert!(result.is_err());
        assert!(!controller.has_process());
        assert!(!routes.is_available());
        assert_eq!(routes.swap_check(), SwapCheck::None);
        assert!(routes.gpus.retry_pair().is_none());
        assert!(routes.inventory().retry_at.is_none());
        // A stale companion must fail before any primary restore is written.
        assert_eq!(read_receipt(&paths.state, &primary), ReceiptLookup::Missing);
        assert_eq!(read_applied(&paths.state).unwrap().unwrap(), last);
        assert!(first.await.is_none());
        assert!(later.await.is_none());
        assert!(incoming.await.is_none());
        drop((old, young));
        changed.measured_at_ms += 1;
    } else {
        assert!(matches!(result.unwrap(), SwapEnd::Reverted));
        assert_eq!(routes.swap_check(), SwapCheck::Waiting);
        assert!(routes.gpus.retry_pair().unwrap() >= began + Duration::from_secs(60));
        assert_eq!(routes.inventory().failures, 1);
        assert!(routes.inventory().retry_at.unwrap() > Instant::now());
        let restored = routes.gpus.ordinary().unwrap();
        assert_eq!(restored.choice, original.choice);
        assert_eq!(restored.used, original.used);
        assert_eq!(routes.served_ids(), served);
        assert_eq!(
            read_applied(&paths.state).unwrap().unwrap().models[0].receipt_digest,
            Some(changed.digest())
        );
        assert_eq!(
            generation(&mut controller, false),
            workers.lock().unwrap()[3].1
        );
        let a = first.await.unwrap();
        pending(&mut later).await;
        pending(&mut incoming).await;
        drop(old);
        let b = later.await.unwrap();
        pending(&mut incoming).await;
        drop(young);
        let c = incoming.await.unwrap();
        for route in [a, b, c] {
            assert_eq!(route.context_tokens, Some(262_144));
            assert!(!route.revoked.is_cancelled());
            assert!(route.gate.as_ref().unwrap().pool().is_none());
        }
        assert!(!routes.gpus.pending());
        controller
            .command(&paths, EngineCommand::Stop { force: false })
            .await
            .unwrap();
    }
    assert_eq!(
        read_receipt(&paths.state, &changed.profile),
        ReceiptLookup::Matched(changed)
    );
    let log = workers.lock().unwrap();
    assert_eq!(
        log.iter().map(|entry| entry.0).collect::<Vec<_>>(),
        if excluded {
            vec![2, 1, 2]
        } else {
            vec![2, 1, 2, 1]
        }
    );
    for (_, pid) in log.iter() {
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
    }
}

#[tokio::test]
async fn late_rejection_restores_the_previous_devices_and_unsent_order() {
    timeout(Duration::from_secs(20), late_rejection(false, false))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_tighter_limit_prevents_rollback_on_an_excluded_card() {
    timeout(Duration::from_secs(20), late_rejection(false, true))
        .await
        .unwrap();
}

#[tokio::test]
async fn late_rejection_of_both_attempts_stops_without_rearming() {
    timeout(Duration::from_secs(20), late_rejection(true, false))
        .await
        .unwrap();
}

#[tokio::test]
async fn late_stop_preempts_both_publication_points() {
    timeout(Duration::from_secs(30), async {
        for stop_at in [3, 4] {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().canonicalize().unwrap();
            let workers = Workers::default();
            let (mut controller, paths, mut changed) = paired(&dir, workers.clone()).await;
            let routes = controller.routes().unwrap();
            retire_pair(&mut controller, &paths).await;
            routes.gpus.expire_for_test(false);
            let before = crate::capacity::read_applied(&paths.state).unwrap();
            let action = {
                let routes = routes.clone();
                let workers = workers.clone();
                let state = paths.state.clone();
                changed.measured_at_ms += 1;
                Box::new(move || {
                    let count = workers.lock().unwrap().len();
                    assert!(!routes.is_available());
                    if count == stop_at {
                        assert!(routes.stop_swap());
                    } else {
                        assert_eq!(count, 3);
                        crate::capacity::write_receipt(&state, &changed).unwrap();
                    }
                })
            };
            controller.begin_swap();
            let result = BEFORE_PUBLISH
                .scope(action, controller.swap_inventory(&paths))
                .await;
            controller.ended_swap();
            assert!(matches!(result.unwrap(), SwapEnd::Stopped));
            assert!(controller.needs_relaunch());
            assert!(!controller.has_process());
            assert!(!routes.is_available());
            assert_eq!(crate::capacity::read_applied(&paths.state).unwrap(), before);
            let log = workers.lock().unwrap();
            assert_eq!(log.len(), stop_at);
            for (_, pid) in log.iter() {
                assert!(!Path::new(&format!("/proc/{pid}")).exists());
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_late_retirement_during_probe_drain_keeps_the_unsent_request() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().canonicalize().unwrap();
    let workers = Workers::default();
    let (mut controller, paths, _) = paired(&dir, workers.clone()).await;
    let routes = controller.routes().unwrap();
    let first = generation(&mut controller, true);
    let ManagedEngine::Llama(process) = controller.process().unwrap() else {
        unreachable!()
    };
    let pool = process.fixed_pools().next().unwrap();
    let session = SessionId::new();
    let run = Some(RunId::new());
    let ordinary = || routes.route_model(session, run, false, PRIMARY, None);
    let assignment = ordinary().await.unwrap();
    let gate = assignment.gate.as_ref().unwrap();
    let lease = gate.acquire().unwrap();

    let script = ProbeScript::new(None);
    script.release();
    controller.script_probes(script.clone());
    let request = CapacityProbeRequest {
        start: CapacityStart::RequestBoundary,
        ..Default::default()
    };
    let Ok((handle, mut transition)) = controller.begin_probe(&paths, request).await else {
        panic!("expected a probe transition");
    };
    // Stop at the drain, after the probe's initial admission checks.
    pending(&mut transition).await;
    assert_eq!(handle.run().phase, CapacityPhase::Stopping);
    assert!(!routes.gpus.has_tickets());
    pool.reject_for_test();
    let ticket = gate.reroute().await;
    drop((lease, assignment));
    assert!(routes.gpus.has_tickets());
    assert_eq!(routes.local_activity(), (0, 0));
    let mut retry = Box::pin(ordinary());
    pending(&mut retry).await;

    let (mut controller, end) = timeout(Duration::from_secs(10), transition).await.unwrap();
    controller.ended_probe(&end);
    assert_eq!(end.run.phase, CapacityPhase::Deferred);
    assert!(script.trigger().is_none());
    assert_eq!(generation(&mut controller, true), first);
    pending(&mut retry).await;
    swap(&mut controller, &paths, first).await;
    let solo = generation(&mut controller, false);
    assert_eq!(*workers.lock().unwrap(), [(2, first), (1, solo)]);
    let route = timeout(Duration::from_secs(2), retry)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(route.context_tokens, Some(262_144));
    drop((ticket, route));
    assert!(!routes.gpus.has_tickets());
    controller
        .command(&paths, EngineCommand::Stop { force: false })
        .await
        .unwrap();
}
