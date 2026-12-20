//! Five roots share enough cache for just one full chat on the automatic split.
use super::*;
use crate::capacity::host::gpu::{
    GpuFreeMemory,
    tests::{FIRST, SECOND},
};
use quip_agent::executor::{InferenceRoute, RouteAdmission};
use quip_models::{CompletionRequest, RequestMessage};
use quip_types::SessionId;
use std::time::Duration;
use tokio::{task::JoinSet, time::timeout};

const WINDOW: u64 = 262_144;

// Keep the actual reservation until the caller releases this turn.
type Turn = (usize, InferenceRoute, Box<dyn Send>);

async fn turn(routes: Arc<EngineRoutes>, session: SessionId, index: usize) -> Turn {
    let route = routes
        .route_model(session, None, false, PRIMARY, Some(WINDOW))
        .await
        .unwrap();
    assert_eq!(route.context_tokens, Some(WINDOW));
    let gate = route.gate.as_ref().unwrap();
    let lease = gate.acquire().unwrap();
    let admission = RouteAdmission::new(&route.permit, Some(gate.as_ref()));
    let pool = admission.pool().unwrap();
    pool.prepare(session, false);
    assert!(admission.acquire().await.unwrap().is_none());
    gate.check_dispatch().await.unwrap();

    let marker = format!("{index:09}");
    let request = CompletionRequest {
        messages: vec![RequestMessage::user(format!(
            "Marker A: {marker}. Stop after the fourth code."
        ))],
        max_output_tokens: Some(64),
        ..Default::default()
    };
    pool.begin(128, 64).unwrap();
    let answer = route.provider.complete(request).await.unwrap();
    pool.end(None);
    assert_eq!(answer.text.trim(), marker);
    (index, route, lease)
}

#[tokio::test]
async fn five_roots_rotate_through_one_full_window_after_a_queued_cancellation() {
    timeout(Duration::from_secs(30), rotate()).await.unwrap();
}

async fn rotate() {
    let root = tempfile::tempdir().unwrap();
    let (plan, paths) = fixture(root.path());
    let mut inventory = two_rtx_4090s();
    inventory.free = [FIRST, SECOND]
        .map(|uuid| GpuFreeMemory {
            uuid: uuid.into(),
            free_mib: Some(16_000),
        })
        .into();
    let runtime = private(root.path().join("runtime"));
    let mut work = PathBuf::new();
    let (mut config, mut engine) = plan
        .with_inventory(Arc::new(inventory))
        .start_with(
            &paths,
            false,
            None,
            None,
            |first, others, stores, worker| {
                assert_eq!(worker.sequences(), 2);
                let usable = worker.usable_pool().unwrap();
                assert!((WINDOW..2 * WINDOW).contains(&usable));
                work = first.working_directory.clone();
                launch_fixture_worker(first, others, stores, runtime, worker)
            },
        )
        .await
        .unwrap();
    let capacity = Arc::new(GenerationCapacity::new(&config));
    let routes = Arc::new(EngineRoutes::launched(
        config.managed_inference.take().unwrap(),
        capacity,
    ));
    let worker = engine.fixed_pools().next().unwrap();
    let snapshot = || {
        let mut slots = Default::default();
        worker.activity(Some(&mut slots));
        slots
    };
    let roots = std::array::from_fn::<_, 5, _>(|_| SessionId::new());
    let start = |i: usize| turn(routes.clone(), roots[i], i);
    let enqueue = async |turns: &mut JoinSet<Turn>, i| {
        let handle = turns.spawn(start(i));
        // Establish arrival order inside the ledger, beyond the loader and route queues.
        while snapshot().pool.unwrap().queued != turns.len() {
            assert!(turns.try_join_next().is_none(), "a second window ran");
            tokio::task::yield_now().await;
        }
        handle
    };

    let mut current = start(0).await;
    let mut turns = JoinSet::new();
    enqueue(&mut turns, 1).await;
    let cancelled = enqueue(&mut turns, 2).await;
    enqueue(&mut turns, 3).await;
    enqueue(&mut turns, 4).await;
    cancelled.abort();
    assert!(
        turns
            .join_next()
            .await
            .unwrap()
            .is_err_and(|e| e.is_cancelled())
    );
    assert_eq!(snapshot().pool.unwrap().queued, 3);
    enqueue(&mut turns, 2).await;

    // The cancelled root returns at the tail. Each root joins again after its first send.
    let mut sends = String::new();
    for (n, i) in [0, 1, 3, 4, 2].into_iter().cycle().take(10).enumerate() {
        assert_eq!(current.0, i);
        let slots = snapshot();
        let pool = slots.pool.unwrap();
        assert_eq!((pool.occupied, pool.queued), (1, (9 - n).min(4)));
        assert_eq!(pool.reserved_tokens, Some(WINDOW));
        let [owner] = slots.owners.as_slice() else {
            panic!("one active root expected");
        };
        assert_eq!(owner.session, roots[i]);
        assert_eq!(owner.reserved_tokens, WINDOW);
        sends.push_str(&format!("{}\n", owner.slot));
        assert_eq!(std::fs::read_to_string(work.join("sends")).unwrap(), sends);
        drop(current);
        if turns.is_empty() {
            assert_eq!(n, 9);
            break;
        }
        current = turns.join_next().await.unwrap().unwrap();
        if n < 5 {
            enqueue(&mut turns, i).await;
        }
    }
    let pool = snapshot().pool.unwrap();
    assert_eq!(
        (pool.occupied, pool.queued, pool.reserved_tokens),
        (0, 0, Some(0))
    );
    assert!(sends.lines().any(|slot| slot == "1"));
    assert!(routes.is_idle());
    drop((worker, routes));
    engine.stop_owned().await.unwrap();
}
