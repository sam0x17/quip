use super::*;
use crate::{
    capacity::host::{
        GpuChoice, LLAMA_GPU,
        gpu::tests::{device, indexed},
    },
    engine::llama::tests::{directory, fixture, linux::launch_fixture_copies, private_temp},
};

fn workers(root: &Path, count: usize) -> Vec<LlamaConfig> {
    let template = fixture(root);
    let state = root.join("state");
    (0..count)
        .map(|index| {
            let id = format!("GPU-{index:08}-2345-6789-abcd-ef0123456789");
            let devices = vec![device(
                &id,
                "NVIDIA GeForce RTX 4090",
                "8.9",
                24_564,
                "595.91.07",
            )];
            let details = vec![indexed(&id, index as u32)];
            let choice = GpuChoice::All;
            let selection =
                LLAMA_GPU.select_all(&devices, Some(&details), Default::default(), &choice);
            let mut config = fixture(&directory(&root.join(index.to_string())));
            config.working_directory = directory(&state.join(format!("worker-{index}")));
            config.weights = template.weights.clone();
            config.projector = template.projector.clone();
            config.idle_timeout_seconds = 0;
            config.gpu_reading = Some(Arc::new(DetectedGpus {
                devices,
                details: Some(details),
                selection,
                choice,
            }));
            config
        })
        .collect()
}

#[tokio::test]
async fn four_copies_start_unloaded_report_collective_activity_and_stop_under_one_lease() {
    let root = private_temp();
    let state = root.path().join("state");
    let configs = workers(root.path(), 4);
    let mut engine = launch_fixture_copies(configs, root.path().join("runtime"))
        .await
        .unwrap();
    let gates = engine.copies().map(LlamaEngine::gate).collect::<Vec<_>>();
    assert_eq!(gates.len(), 4);
    assert_eq!(
        engine
            .copies()
            .map(LlamaEngine::pid)
            .collect::<BTreeSet<_>>()
            .len(),
        4
    );
    assert_eq!(
        engine
            .copies()
            .map(|r| r.control.address)
            .collect::<BTreeSet<_>>()
            .len(),
        4
    );
    assert!(matches!(
        engine_lease(&state),
        Err(LlamaError::PreviousEngineAlive)
    ));
    assert_eq!(engine.status().await.unwrap().unwrap().loaded_models, 0);
    engine.guard_loads(Arc::new(|| false));
    assert!(
        engine
            .copies()
            .all(|router| !router.gate.loader.load_allowed.get().unwrap()())
    );
    let held = gates[3].acquire().unwrap();
    assert!(matches!(engine.prepare_stop().await, Err(LlamaError::Busy)));
    drop(gates[0].acquire().unwrap());
    drop(held);
    for i in [1, 3] {
        let dir = state.join(format!("worker-{i}"));
        fs::write(dir.join("model-state"), "loaded").unwrap();
        fs::write(
            dir.join("metrics"),
            "llamacpp:requests_processing 1\nllamacpp:requests_deferred 2\n",
        )
        .unwrap();
    }
    let status = engine.status().await.unwrap().unwrap();
    assert_eq!(status.loaded_models, 2);
    assert_eq!((status.active_requests, status.queued_requests), (2, 4));
    assert!(matches!(engine.prepare_stop().await, Err(LlamaError::Busy)));
    for i in [1, 3] {
        fs::write(state.join(format!("worker-{i}/model-state")), "unloaded").unwrap();
    }
    let permit = engine.prepare_stop().await.unwrap();
    assert!(gates.iter().all(|gate| gate.acquire().is_err()));
    engine.stop_prepared(permit).await.unwrap();
    assert!(gates.iter().all(|gate| gate.acquire().is_err()));
    drop(settled_engine_lease(&state).await.unwrap());
}

#[tokio::test]
async fn a_rejected_copy_reaps_its_siblings_before_fallback() {
    assert!(matches!(
        LlamaEngine::start_copies(vec![]).await,
        Err(LlamaError::Invalid(_))
    ));
    let root = private_temp();
    let state = root.path().join("state");
    let mut configs = workers(root.path(), 3);
    configs[1].output_tokens = 0;
    assert!(matches!(
        launch_fixture_copies(configs, root.path().join("runtime")).await,
        Err(LlamaError::Invalid(_))
    ));
    assert!(state.join("worker-0/router-args").exists());
    assert!(state.join("worker-2/router-args").exists());
    drop(settled_engine_lease(&state).await.unwrap());
}

#[tokio::test]
async fn peer_exit_drains_a_healthy_answer_before_releasing_the_generation() {
    let root = private_temp();
    let state = root.path().join("state");
    let mut engine = launch_fixture_copies(workers(root.path(), 3), root.path().join("runtime"))
        .await
        .unwrap();
    let gates = engine.copies().map(LlamaEngine::gate).collect::<Vec<_>>();
    let held = gates[0].acquire().unwrap();
    engine.peers[1].child.kill().await.unwrap();
    assert!(
        timeout(Duration::from_millis(50), engine.wait_for_exit())
            .await
            .is_err()
    );
    assert!(gates.iter().all(|gate| gate.acquire().is_err()));
    assert!(matches!(
        engine_lease(&state),
        Err(LlamaError::PreviousEngineAlive)
    ));
    drop(held);
    timeout(Duration::from_secs(10), engine.wait_for_exit())
        .await
        .unwrap()
        .unwrap();
    drop(settled_engine_lease(&state).await.unwrap());
}

#[tokio::test]
async fn overlapping_device_assignments_fail_before_creating_any_router() {
    let root = private_temp();
    let mut configs = workers(root.path(), 2);
    configs[1].gpu_reading = configs[0].gpu_reading.clone();
    assert!(matches!(
        launch_fixture_copies(configs, root.path().join("runtime")).await,
        Err(LlamaError::Invalid(_))
    ));
    assert!(!root.path().join("state/worker-0/router-args").exists());
    assert!(!root.path().join("state/worker-1/router-args").exists());
}
