//! The oMLX fixture can report active requests after local cancellation.
//! Exercise both kinds of waiting request against that same generation.

use super::*;
use crate::{
    capacity::{ContextCapacity, elastic::rows_check::Rows},
    engine::{omlx::tests::start_mock, pool::ORPHAN_AFTER},
    execution::BackendModels,
};
use quip_models::catalog::catalog_entry;
use std::fs;
use tokio::task::JoinHandle;

const MODEL: &str = "qwen4-abliterated";
const ADDED: &str = "qwen4-standard";

async fn fixture(
    root: &Path,
) -> (
    RuntimePaths,
    EngineController,
    Arc<EngineRoutes>,
    Arc<Semaphore>,
) {
    let paths = RuntimePaths::new(root.join("state"), root.join("config")).unwrap();
    let directory = Directory::create(&paths.state).unwrap();
    Directory::create(&paths.config).unwrap();
    // The controller needs a relaunch plan even though neither transition
    // should ever get as far as launching. Use the portable sparse fixture.
    let (plan, _) = ManagedLlamaPlan::fixture(
        paths.config.clone(),
        paths.state.clone(),
        Default::default(),
        "/fixture/quip-exec".into(),
    );
    fs::write(root.join("fixed-rows"), []).unwrap();
    let engine = start_mock(root).await.unwrap();
    let admission = engine.admission();
    let endpoint = admission.try_acquire(0).unwrap().endpoint_config().unwrap();
    let mut config = ExecutionConfig::for_backend(
        endpoint,
        BackendModels::omlx(catalog_entry(MODEL).unwrap()),
        "/fixture/quip-exec".into(),
    )
    .unwrap();
    let rows = Rows::new(2, 65_536).unwrap();
    config.capacity = ContextCapacity::configured(rows.window);
    config.full_window = true;
    let inference = ManagedInference::new(
        admission,
        config.provider.clone(),
        None,
        Some((rows, Duration::from_millis(10), engine.pid())),
    )
    .unwrap();
    let writer = inference.row_writer();
    let routes = Arc::new(EngineRoutes::launched(
        inference,
        Arc::new(GenerationCapacity::new(&config)),
    ));
    config.configure_chat_models("oMLX", [MODEL, ADDED]);
    routes.set_next(Arc::new(GenerationCapacity::new(&config)));
    let controller = EngineController {
        managed: Some(Managed {
            plan: Arc::new(EnginePlan::Llama(plan)),
            directory,
            routes: routes.clone(),
            process: Some(ManagedEngine::Omlx(Box::new(engine))),
            inhibited: false,
            relaunch_pending: None,
        }),
        external: false,
        last_probe: None,
        automatic: None,
        probe_script: None,
    };
    (paths, controller, routes, writer)
}

async fn stream(routes: &EngineRoutes) -> (InferenceRoute, Box<dyn Send>) {
    let route = routes
        .route_model(SessionId::new(), None, false, MODEL, None)
        .await
        .unwrap();
    let gate = route.gate.as_ref().unwrap();
    let lease = gate.acquire().unwrap();
    gate.check_dispatch().await.unwrap();
    gate.pool().unwrap().begin(1_024, 4_096).unwrap();
    gate.pool().unwrap().dispatched().unwrap();
    (route, lease)
}

fn finish(stream: (InferenceRoute, Box<dyn Send>)) {
    stream.0.gate.as_ref().unwrap().pool().unwrap().end(None);
}

fn request(routes: &Arc<EngineRoutes>, model: &'static str, full: bool) -> JoinHandle<Routing> {
    let routes = routes.clone();
    tokio::spawn(async move {
        routes
            .routing(
                SessionId::new(),
                None,
                false,
                model,
                full.then_some(FULL_CONTEXT_TOKENS),
            )
            .await
    })
}

async fn until(done: impl Fn() -> bool) {
    while !done() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn blocked(request: JoinHandle<Routing>) {
    let Routing::Blocked(reason) = request.await.unwrap() else {
        panic!("the interrupted stream still owns its row");
    };
    assert!(reason.contains(ORPHANED_DRAIN), "{reason}");
}

#[tokio::test]
async fn an_orphan_releases_window_and_inventory_waiters_without_stopping_healthy_work() {
    let root = tempfile::tempdir().unwrap();
    let (paths, mut controller, routes, writer) =
        fixture(&root.path().canonicalize().unwrap()).await;
    let mode = root.path().join("fixture-mode");
    tokio::time::timeout(ORPHAN_AFTER + Duration::from_secs(30), async {
        let healthy = stream(&routes).await;
        let cancelled = stream(&routes).await;
        let added = request(&routes, ADDED, false);
        until(|| routes.inventory().waiters == 1).await;
        let full = request(&routes, MODEL, true);
        until(|| routes.windows.pending().is_some()).await;
        let ordinary = request(&routes, MODEL, false);
        until(|| routes.windows.waiters() == 3).await;

        fs::write(&mode, "active").unwrap();
        drop(cancelled);
        until(|| routes.has_orphaned_rows() && root.path().join("observed-active").exists()).await;
        assert_eq!(routes.swap_check(), SwapCheck::Waiting);
        assert!(!full.is_finished() && !ordinary.is_finished() && !added.is_finished());
        assert!(!healthy.0.revoked.is_cancelled());
        finish(healthy);
        until(|| routes.swap_check() == SwapCheck::Due).await;
        assert!(matches!(
            controller.process().unwrap().prepare_stop().await,
            Err(RuntimeError::Remote(error)) if error.code == ErrorCode::Busy
        ));

        // The 1M request owns the FIFO head. Releasing it lets an ordinary
        // chat use the other row even while the backend still says active.
        assert!(matches!(
            controller.swap_inventory(&paths).await.unwrap(),
            SwapEnd::Unchanged
        ));
        blocked(full).await;
        let Routing::Ready(next) = ordinary.await.unwrap() else {
            panic!("the ordinary profile should still be available");
        };
        let gate = next.gate.as_ref().unwrap();
        let lease = gate.acquire().unwrap();
        gate.check_dispatch().await.unwrap();
        drop((lease, next));
        assert!(routes.offers_full_window(MODEL));

        assert_eq!(routes.swap_check(), SwapCheck::Due);
        assert!(matches!(
            controller.swap_inventory(&paths).await.unwrap(),
            SwapEnd::Deferred
        ));
        blocked(added).await;
        blocked(request(&routes, ADDED, false)).await;
        assert_eq!(routes.inventory().waiters, 0);
        assert_eq!(routes.windows.waiters(), 0);
        assert_eq!(routes.swap_check(), SwapCheck::Waiting);
        assert!(routes.has_orphaned_rows());

        assert_eq!(routes.local_activity(), (0, 0));
        let held = writer.try_acquire().unwrap();
        // On this single-thread runtime the stop checks its lock before
        // the orphan can poll again. The server would now answer idle.
        fs::write(&mode, "idle").unwrap();
        assert!(matches!(
            controller.process().unwrap().prepare_stop().await,
            Err(RuntimeError::Remote(error)) if error.code == ErrorCode::Busy
        ));
        assert!(routes.stop_would_interrupt());
        until(|| !routes.has_orphaned_rows()).await;
        // The orphan has become a writer. A clean stop must still wait
        // although the server already reports zero requests.
        assert_eq!(routes.local_activity(), (1, 0));
        assert!(matches!(
            controller.process().unwrap().prepare_stop().await,
            Err(RuntimeError::Remote(error)) if error.code == ErrorCode::Busy
        ));
        assert!(routes.stop_would_interrupt());
        drop(held);
        let one = stream(&routes).await;
        let two = stream(&routes).await;
        finish(one);
        finish(two);
        until(|| routes.local_activity() == (0, 0)).await;
        assert!(!routes.stop_would_interrupt());
        controller.process().unwrap().stop(false).await.unwrap();
    })
    .await
    .expect("orphaned stream stranded the request queue");
}

#[tokio::test]
async fn a_forced_stop_can_end_an_unconfirmed_stream() {
    let root = tempfile::tempdir().unwrap();
    let (paths, mut controller, routes, _) = fixture(&root.path().canonicalize().unwrap()).await;
    let cancelled = stream(&routes).await;
    fs::write(root.path().join("fixture-mode"), "active").unwrap();
    drop(cancelled);
    assert!(routes.stop_would_interrupt());
    let status = tokio::time::timeout(
        Duration::from_secs(45),
        controller.command(&paths, EngineCommand::Stop { force: true }),
    )
    .await
    .expect("forced stop waited for an unconfirmed stream")
    .unwrap();
    assert!(status.inhibited);
    assert!(status.process_id.is_none());
}
