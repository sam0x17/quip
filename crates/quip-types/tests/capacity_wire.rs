use quip_types::*;
use serde_json::json;

fn round_trip<T>(value: &T, wire: serde_json::Value)
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    assert_eq!(serde_json::to_value(value).unwrap(), wire);
    assert_eq!(&serde_json::from_value::<T>(wire).unwrap(), value);
}

#[test]
fn capacity_commands_have_stable_wire_forms() {
    round_trip(&CapacityCommand::Status, json!({"type": "status"}));
    round_trip(&CapacityCommand::Cancel, json!({"type": "cancel"}));
    round_trip(
        &CapacityCommand::CancelObserved {
            run_id: "r1".into(),
        },
        json!({"type":"cancel_observed","data":{"run_id":"r1"}}),
    );
    round_trip(
        &CapacityCommand::ProbeAutomaticMac {
            revision: 7,
            digest: "snapshot".into(),
            model: "qwen4-standard".into(),
        },
        json!({"type":"probe_automatic_mac","data":{
            "revision":7, "digest":"snapshot", "model":"qwen4-standard"
        }}),
    );
    round_trip(
        &CapacityCommand::ProbePlan {
            revision: 7,
            digest: "snapshot".into(),
            model: "qwen4-standard".into(),
            sequences: 2,
            window_tokens: 65_536,
        },
        json!({"type":"probe_plan","data":{
            "revision":7, "digest":"snapshot", "model":"qwen4-standard",
            "sequences":2, "window_tokens":65536,
        }}),
    );
    round_trip(
        &CapacityCommand::CancelRun {
            model: "qwen4-standard".into(),
            run_id: "r1".into(),
        },
        json!({"type": "cancel_run", "data": {"model": "qwen4-standard", "run_id": "r1"}}),
    );
    round_trip(
        &CapacityCommand::ProbeModel {
            model: "qwen4-standard".into(),
            request: CapacityProbeRequest::default(),
        },
        json!({"type": "probe_model", "data": {
            "model": "qwen4-standard",
            "request": CapacityProbeRequest::default(),
        }}),
    );
    round_trip(
        &CapacityCommand::FullContext {
            start: CapacityStart::Idle,
            wait_seconds: Some(120),
        },
        json!({"type": "full_context", "data": {"start": "idle", "wait_seconds": 120}}),
    );
    round_trip(
        &CapacityCommand::Overlap {
            start: CapacityStart::Idle,
            wait_seconds: Some(120),
        },
        json!({"type": "overlap", "data": {"start": "idle", "wait_seconds": 120}}),
    );
    let overlap = CapacityCommand::Overlap {
        start: CapacityStart::TurnBoundary,
        wait_seconds: None,
    };
    round_trip(
        &overlap,
        json!({"type": "overlap", "data": {"start": "turn_boundary"}}),
    );
    assert_eq!(
        serde_json::from_value::<CapacityCommand>(json!({"type": "overlap", "data": {}})).unwrap(),
        overlap
    );
    round_trip(
        &CapacityCommand::Start(CapacityProbeRequest {
            scope: CapacityScope::ContextOnly,
            start: CapacityStart::RequestBoundary,
            dry_run: true,
            wait_seconds: Some(120),
            include_offload: true,
            trigger: CapacityTrigger::Setup,
            allow_partial_offload: true,
            full_context: false,
        }),
        json!({"type": "start", "data": {
            "scope": "context_only",
            "start": "request_boundary",
            "dry_run": true,
            "wait_seconds": 120,
            "include_offload": true,
            "trigger": "setup",
            "allow_partial_offload": true,
        }}),
    );
    // Without the partial offload step the field is left out, so a daemon
    // from before it reads the request unchanged.
    let plain = serde_json::to_value(CapacityProbeRequest::default()).unwrap();
    assert!(plain.get("allow_partial_offload").is_none(), "{plain}");
    assert!(plain.get("full_context").is_none(), "{plain}");
    let trial = CapacityProbeRequest {
        dry_run: true,
        full_context: true,
        ..Default::default()
    };
    let encoded = serde_json::to_value(&trial).unwrap();
    assert_eq!(encoded["full_context"], true);
    assert_eq!(
        serde_json::from_value::<CapacityProbeRequest>(encoded).unwrap(),
        trial
    );
    round_trip(
        &CapacityCommand::Apply(CapacityApplyRequest {
            run_id: "0123-abcd".into(),
            start: CapacityStart::Idle,
            wait_seconds: Some(60),
        }),
        json!({"type": "apply", "data": {
            "run_id": "0123-abcd",
            "start": "idle",
            "wait_seconds": 60,
        }}),
    );
    let apply: CapacityApplyRequest = serde_json::from_value(json!({"run_id": "r1"})).unwrap();
    assert_eq!(
        (apply.start, apply.wait_seconds),
        (CapacityStart::TurnBoundary, None)
    );
    // Every field has a default: a full probe at a turn boundary, applied,
    // after the daemon's default wait, as an explicit request.
    let start: CapacityProbeRequest = serde_json::from_value(json!({})).unwrap();
    assert_eq!(start, CapacityProbeRequest::default());
    assert_eq!(
        (start.scope, start.start, start.trigger),
        (
            CapacityScope::Full,
            CapacityStart::TurnBoundary,
            CapacityTrigger::Explicit
        )
    );
    assert_eq!(
        serde_json::to_value(CapacityStart::Idle).unwrap(),
        json!("idle")
    );
    assert_eq!(
        serde_json::to_value(CapacityTrigger::Automatic).unwrap(),
        json!("automatic")
    );

    let request = ClientAction::Capacity(Box::new(CapacityCommand::Status));
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        json!({"type": "capacity", "data": {"type": "status"}})
    );
}

#[test]
fn whole_probe_estimates_are_optional_and_age_together() {
    let estimate = CapacityProbeEta {
        seconds: 301,
        with_retries_seconds: 850,
    };
    let progress = CapacityProgress {
        step: 5,
        steps: 7,
        detail: "Validating".into(),
        eta_seconds: Some(290),
        probe_eta: Some(estimate),
        ..Default::default()
    };
    let mut wire = json!({"step":5,"steps":7,"detail":"Validating","eta_seconds":290,
        "probe_eta":{"seconds":301,"with_retries_seconds":850}});
    round_trip(&progress, wire.clone());
    wire.as_object_mut().unwrap().remove("probe_eta");
    assert_eq!(
        serde_json::from_value::<CapacityProgress>(wire)
            .unwrap()
            .probe_eta,
        None
    );
    assert_eq!(
        estimate.remaining(300),
        Some(CapacityProbeEta {
            seconds: 1,
            with_retries_seconds: 550
        })
    );
    assert_eq!(estimate.remaining(301), None);
    assert_eq!(estimate.remaining(u64::MAX), None);
    assert_eq!(
        CapacityProbeEta {
            seconds: 90,
            with_retries_seconds: 60
        }
        .remaining(0),
        None
    );
}

#[test]
fn progress_can_report_one_prompts_live_counters() {
    round_trip(
        &CapacityProgress {
            step: 7,
            steps: 7,
            detail: "Validating".into(),
            eta_seconds: Some(240),
            probe_eta: None,
            prefill: Some(CapacityPrefill {
                processed: 120_000,
                total: 600_000,
                last_update_seconds: 1,
            }),
            notice: None,
        },
        json!({"step": 7, "steps": 7, "detail": "Validating", "eta_seconds": 240,
              "prefill":{"processed":120000,"total":600000,"last_update_seconds":1}}),
    );
}

#[test]
fn capacity_status_has_a_stable_wire_form_and_reads_sparse_replies() {
    let session = SessionId::new();
    let status = CapacityStatus {
        backend: EngineBackend::Omlx,
        probe_model: Some("qwen4-abliterated".into()),
        current: Some(CapacitySummary {
            context_tokens: 262_144,
            instances: 2,
            automatic: true,
            measured_at: Some(1_796_774_400_000),
            reason: "measured on 2026-12-09".into(),
            memory: vec![MemoryMode::SsdPle, MemoryMode::SsdPle],
            gpus: Vec::new(),
        }),
        run: Some(CapacityRun {
            run_id: "0193a0b0-0000-7000-8000-000000000000".into(),
            phase: CapacityPhase::Measuring,
            started_at: 1_796_774_400_000,
            updated_at: 1_796_774_460_000,
            detail: None,
            deferred: None,
            progress: Some(CapacityProgress {
                step: 3,
                steps: 7,
                detail: "validating 524,288 tokens".into(),
                eta_seconds: Some(420),
                probe_eta: None,
                prefill: None,
                notice: None,
            }),
            before: None,
            after: None,
            proposal: None,
            applies_at_next_start: false,
            automatic: false,
        }),
        work: Some(CapacityWork {
            running: vec![CapacityChat {
                session_id: session,
                name: "refactor".into(),
            }],
            waiting: Vec::new(),
        }),
        other_health: Default::default(),
        health: None,
        auto_probe: Default::default(),
    };
    round_trip(
        &status,
        json!({
            "backend": "omlx",
            "probe_model": "qwen4-abliterated",
            "current": {
                "context_tokens": 262_144,
                "instances": 2,
                "automatic": true,
                "measured_at": 1_796_774_400_000_u64,
                "reason": "measured on 2026-12-09",
                "memory": ["ssd_ple", "ssd_ple"],
            },
            "run": {
                "run_id": "0193a0b0-0000-7000-8000-000000000000",
                "phase": "measuring",
                "started_at": 1_796_774_400_000_u64,
                "updated_at": 1_796_774_460_000_u64,
                "progress": {
                    "step": 3,
                    "steps": 7,
                    "detail": "validating 524,288 tokens",
                    "eta_seconds": 420,
                },
                "applies_at_next_start": false,
            },
            "work": {"running": [{"session_id": session.to_string(), "name": "refactor"}]},
        }),
    );
    // Health and an auto_probe mode other than the default are sent; an
    // automatic run says so.
    let mut unhealthy = status.clone();
    unhealthy.health = Some(CapacityHealth {
        cap_tokens: Some(387_000),
        cap_notice: Some("Capacity errors at 430,000 tokens (2 in 24 h)".into()),
        suspect: None,
        degraded: None,
        pool_notice: None,
        pipeline_off: None,
    });
    unhealthy.other_health.insert(
        "qwen4-standard".into(),
        CapacityHealth {
            cap_tokens: Some(135_000),
            ..Default::default()
        },
    );
    unhealthy.auto_probe = AutoProbe::Idle;
    unhealthy.run.as_mut().unwrap().automatic = true;
    let value = serde_json::to_value(&unhealthy).unwrap();
    assert_eq!(
        value["health"],
        json!({"cap_tokens": 387_000, "cap_notice": "Capacity errors at 430,000 tokens (2 in 24 h)"})
    );
    assert_eq!(
        value["other_health"],
        json!({"qwen4-standard":{"cap_tokens":135_000}})
    );
    assert_eq!(value["auto_probe"], "idle");
    assert_eq!(value["run"]["automatic"], true);
    assert_eq!(
        serde_json::from_value::<CapacityStatus>(value).unwrap(),
        unhealthy
    );
    round_trip(
        &CapacityHealth {
            pool_notice: Some("Waiting for the engine".into()),
            ..Default::default()
        },
        json!({"pool_notice":"Waiting for the engine"}),
    );
    // A mode from a later daemon reads as unknown.
    let later: CapacityStatus =
        serde_json::from_value(json!({"backend": "omlx", "auto_probe": "nightly"})).unwrap();
    assert_eq!(later.auto_probe, AutoProbe::Unknown);
    assert_eq!(later.probe_model, None);
    assert!(
        serde_json::to_value(&later)
            .unwrap()
            .get("probe_model")
            .is_none()
    );
    let result = ServerResult::Capacity(Box::new(status.clone()));
    let value = serde_json::to_value(&result).unwrap();
    assert_eq!(value["type"], "capacity");
    assert!(matches!(
        serde_json::from_value::<ServerResult>(value).unwrap(),
        ServerResult::Capacity(decoded) if *decoded == status
    ));

    // A run with only the required fields reads.
    let sparse: CapacityRun = serde_json::from_value(json!({
        "run_id": "run",
        "phase": "deferred",
        "started_at": 1,
        "updated_at": 2,
    }))
    .unwrap();
    assert_eq!(sparse.phase, CapacityPhase::Deferred);
    assert!(sparse.phase.is_finished());
    assert!(!CapacityPhase::Applying.is_finished());
    assert!(!sparse.applies_at_next_start);
    let none: CapacityStatus = serde_json::from_value(json!({"backend": "none"})).unwrap();
    assert_eq!((none.current, none.run, none.work), (None, None, None));
}

/// The GPUs a split launch runs on are sent only by a daemon on a host
/// that lists several; a reply without them reads as none.
#[test]
fn a_capacity_summary_names_its_gpus_only_when_there_are_several() {
    let summary = CapacitySummary {
        context_tokens: 765_952,
        instances: 1,
        automatic: true,
        measured_at: Some(1_796_774_400_000),
        reason: "measured on 2026-12-09 across 2 GPUs; configured 1,048,576".into(),
        memory: Vec::new(),
        gpus: vec![
            "GPU 0 (GPU-e97ced9a…)".into(),
            "GPU 1 (GPU-f3a81c52…)".into(),
        ],
    };
    round_trip(
        &summary,
        json!({
            "context_tokens": 765_952,
            "instances": 1,
            "automatic": true,
            "measured_at": 1_796_774_400_000_u64,
            "reason": "measured on 2026-12-09 across 2 GPUs; configured 1,048,576",
            "gpus": ["GPU 0 (GPU-e97ced9a…)", "GPU 1 (GPU-f3a81c52…)"],
        }),
    );
    let single = CapacitySummary {
        gpus: Vec::new(),
        ..summary
    };
    let value = serde_json::to_value(&single).unwrap();
    assert!(value.get("gpus").is_none(), "{value}");
    assert_eq!(
        serde_json::from_value::<CapacitySummary>(value).unwrap(),
        single
    );
}

#[test]
fn memory_modes_read_per_instance_and_tolerate_later_modes() {
    let summary: CapacitySummary = serde_json::from_value(json!({
        "context_tokens": 1,
        "instances": 1,
        "automatic": true,
        "reason": "r",
    }))
    .unwrap();
    // A daemon before memory modes says nothing about them.
    assert_eq!(
        (summary.memory.clone(), summary.memory_mode()),
        (Vec::new(), None)
    );
    let mixed = CapacitySummary {
        memory: vec![MemoryMode::Resident, MemoryMode::SsdPle],
        ..summary.clone()
    };
    assert_eq!(mixed.memory_mode(), None);
    let shared = CapacitySummary {
        memory: vec![MemoryMode::SsdPle; 2],
        ..summary
    };
    assert_eq!(shared.memory_mode(), Some(MemoryMode::SsdPle));
    assert_eq!(MemoryMode::SsdPle.label(), "SSD-backed embeddings");
    assert_eq!(
        serde_json::from_value::<MemoryMode>(json!("quantized_kv")).unwrap(),
        MemoryMode::Unknown
    );
    round_trip(&MemoryMode::Resident, json!("resident"));
}

#[test]
fn engine_status_carries_a_running_probe_and_reads_older_daemons() {
    let probing = EngineStatus {
        backend: EngineBackend::LlamaCpp,
        inhibited: false,
        process_id: None,
        activity: None,
        affected_runs: Vec::new(),
        gpus: Vec::new(),
        next_gpus: None,
        gpu_switch_error: None,
        gpu_budgets: Vec::new(),
        assignments: Vec::new(),
        pool: None,
        gpu_wait: None,
        probe: Some(Box::new(CapacityRun {
            run_id: "run-1".into(),
            phase: CapacityPhase::Measuring,
            started_at: 1,
            updated_at: 2,
            detail: None,
            deferred: None,
            progress: None,
            before: None,
            after: None,
            proposal: None,
            applies_at_next_start: false,
            automatic: false,
        })),
    };
    let value = serde_json::to_value(&probing).unwrap();
    assert_eq!(value["probe"]["phase"], "measuring");
    assert_eq!(
        serde_json::from_value::<EngineStatus>(value).unwrap(),
        probing
    );
    // No probe is left out, so older clients see the shape they know, and
    // a daemon from before the field reports none.
    let idle = EngineStatus {
        probe: None,
        ..probing.clone()
    };
    let value = serde_json::to_value(&idle).unwrap();
    assert!(value.get("probe").is_none(), "{value}");
    let older: EngineStatus = serde_json::from_value(json!({
        "backend": "llama_cpp",
        "inhibited": false,
        "process_id": null,
        "activity": null,
        "affected_runs": [],
    }))
    .unwrap();
    assert_eq!(older, idle);

    // A phase a later daemon adds reads as unknown rather than failing the
    // whole status, so `quip engine status`, doctor and the TUI's GPU wait
    // poll keep working during its probes.
    let mut newer = serde_json::to_value(&probing).unwrap();
    newer["probe"]["phase"] = json!("waiting_for_gpu");
    let newer: EngineStatus = serde_json::from_value(newer).unwrap();
    let run = newer.probe.unwrap();
    assert_eq!(run.phase, CapacityPhase::Unknown);
    assert!(!run.phase.is_finished());
    let newer: CapacityStatus = serde_json::from_value(json!({
        "backend": "omlx",
        "run": {"run_id": "run", "phase": "paused", "started_at": 1, "updated_at": 2},
    }))
    .unwrap();
    assert_eq!(newer.run.unwrap().phase, CapacityPhase::Unknown);
}
