use quip_types::*;
use serde_json::json;

#[test]
fn engine_activity_reports_sleeping_models_and_reads_older_daemons() {
    let sleeping = EngineActivity {
        loaded_models: 0,
        loading_models: 0,
        sleeping_models: 1,
        active_requests: 0,
        queued_requests: 0,
    };
    assert_eq!(
        serde_json::to_value(sleeping).unwrap(),
        json!({
            "loaded_models": 0,
            "loading_models": 0,
            "sleeping_models": 1,
            "active_requests": 0,
            "queued_requests": 0
        })
    );
    // A daemon from before this field reports no sleeping models.
    let older: EngineActivity = serde_json::from_value(json!({
        "loaded_models": 1,
        "loading_models": 0,
        "active_requests": 2,
        "queued_requests": 3
    }))
    .unwrap();
    assert_eq!(
        older,
        EngineActivity {
            loaded_models: 1,
            loading_models: 0,
            sleeping_models: 0,
            active_requests: 2,
            queued_requests: 3,
        }
    );
}

#[test]
fn slot_reservations_are_optional_on_the_wire() {
    let run = RunId::new();
    let legacy = json!({"run": run, "admitted": true, "slot": 1});
    let mut row: EngineAssignment = serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(row.reserved_tokens, None);
    assert_eq!(serde_json::to_value(row).unwrap(), legacy);

    row.reserved_tokens = Some(131_073);
    let value = serde_json::to_value(row).unwrap();
    assert_eq!(value["reserved_tokens"], 131_073);
    assert_eq!(
        serde_json::from_value::<EngineAssignment>(value).unwrap(),
        row
    );
}

#[test]
fn engine_status_carries_a_gpu_wait_and_reads_older_daemons() {
    let message = "GPU has 21,300 MiB free; the 184,320-token context needs 23,968 MiB. \
                   Process 48213 (python3) uses 2,600 MiB.";
    let waiting = EngineStatus {
        backend: EngineBackend::LlamaCpp,
        inhibited: false,
        process_id: Some(4242),
        activity: None,
        affected_runs: Vec::new(),
        gpus: Vec::new(),
        next_gpus: None,
        gpu_switch_error: None,
        gpu_budgets: Vec::new(),
        assignments: Vec::new(),
        pool: Some(Box::new(quip_types::EnginePool {
            slots: 4,
            limit: 3,
            occupied: 3,
            queued: 2,
            waiting_for: Some(quip_types::PoolWait::AdmissionLimit),
            storing: 0,
            draining: 1,
            shared_tokens: Some(524_288),
            reserved_tokens: Some(393_216),
        })),
        gpu_wait: Some(message.into()),
        probe: None,
    };
    let value = serde_json::to_value(&waiting).unwrap();
    assert_eq!(value["gpu_wait"], json!(message));
    assert_eq!(value["pool"]["reserved_tokens"], json!(393_216));
    assert_eq!(value["pool"]["draining"], json!(1));
    assert_eq!(value["pool"]["waiting_for"], "admission_limit");
    let mut pool = value["pool"].clone();
    pool["waiting_for"] = json!("future_reason");
    let read = |v| serde_json::from_value::<quip_types::EnginePool>(v).unwrap();
    assert_eq!(
        read(pool.clone()).waiting_for,
        Some(quip_types::PoolWait::Unknown)
    );
    pool.as_object_mut().unwrap().remove("waiting_for");
    let older = read(pool.clone());
    assert_eq!(older.waiting_for, None);
    assert_eq!(serde_json::to_value(older).unwrap(), pool);
    assert_eq!(
        serde_json::from_value::<EngineStatus>(value).unwrap(),
        waiting
    );

    // Nothing to wait for is left out, so older clients see the shape they
    // know.
    let idle = EngineStatus {
        gpu_wait: None,
        pool: None,
        ..waiting
    };
    let value = serde_json::to_value(&idle).unwrap();
    assert!(value.get("gpu_wait").is_none(), "{value}");
    assert!(value.get("pool").is_none(), "{value}");

    // A daemon from before this field reports no wait.
    let older: EngineStatus = serde_json::from_value(json!({
        "backend": "llama_cpp",
        "inhibited": false,
        "process_id": 4242,
        "activity": null,
        "affected_runs": []
    }))
    .unwrap();
    assert_eq!(older, idle);
    for field in ["gpus", "next_gpus", "gpu_switch_error", "gpu_budgets"] {
        assert!(value.get(field).is_none());
    }
    let changing = EngineStatus {
        gpus: vec!["GPU 0".into(), "GPU 1".into()],
        next_gpus: Some(NextGpus {
            gpus: vec!["GPU 0".into()],
            waiting_for: "nothing to use the engine".into(),
            blocked: None,
        }),
        ..idle
    };
    let value = serde_json::to_value(&changing).unwrap();
    assert_eq!(value["next_gpus"]["gpus"], json!(["GPU 0"]));
    assert!(value["next_gpus"].get("blocked").is_none());
    assert_eq!(
        serde_json::from_value::<EngineStatus>(value).unwrap(),
        changing
    );
}
