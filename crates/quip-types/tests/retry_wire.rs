use quip_types::*;
use serde_json::json;

fn run_json() -> serde_json::Value {
    json!({
        "id": RunId::new(),
        "session_id": SessionId::new(),
        "branch_id": BranchId::new(),
        "epoch": 3,
        "state": "waiting",
        "reason": null,
    })
}

#[test]
fn older_run_records_load_and_an_empty_retry_record_is_omitted() {
    let old = run_json();
    let run: Run = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(run.model_retry, None);
    assert_eq!(serde_json::to_value(&run).unwrap(), old);
}

#[test]
fn a_retry_record_round_trips_with_tagged_statuses() {
    let mut run: Run = serde_json::from_value(run_json()).unwrap();
    run.model_retry = Some(ModelRetry {
        attempt: 1,
        max_attempts: 2,
        cause: Some(TransientCause::EngineBusy),
        error: "Model 'qwen' is already being loaded".into(),
        status: ModelRetryStatus::Scheduled {
            delay_ms: 2_000,
            scheduled_at: 1_000,
            eligible_at: 3_000,
        },
    });
    let value = serde_json::to_value(&run).unwrap();
    assert_eq!(
        value["model_retry"],
        json!({
            "attempt": 1,
            "max_attempts": 2,
            "cause": "engine_busy",
            "error": "Model 'qwen' is already being loaded",
            "status": {"state": "scheduled", "delay_ms": 2000, "scheduled_at": 1000, "eligible_at": 3000},
        })
    );
    assert_eq!(serde_json::from_value::<Run>(value).unwrap(), run);
    for status in [
        ModelRetryStatus::Requesting { started_at: 9 },
        ModelRetryStatus::Failed {
            retry_not_before: None,
            final_transient: true,
        },
        ModelRetryStatus::Cancelled,
        ModelRetryStatus::Interrupted,
    ] {
        let encoded = serde_json::to_value(&status).unwrap();
        assert_eq!(
            serde_json::from_value::<ModelRetryStatus>(encoded).unwrap(),
            status
        );
    }
    let failed = ModelRetry {
        attempt: 0,
        max_attempts: 0,
        cause: None,
        error: "invalid API key".into(),
        status: ModelRetryStatus::Failed {
            retry_not_before: None,
            final_transient: false,
        },
    };
    let encoded = serde_json::to_value(&failed).unwrap();
    assert!(encoded.get("cause").is_none());
    assert_eq!(
        serde_json::from_value::<ModelRetry>(encoded).unwrap(),
        failed
    );
    assert!(!failed.is_live());
}

#[test]
fn causes_and_statuses_from_a_newer_quip_decode_as_unknown() {
    assert_eq!(
        serde_json::from_value::<TransientCause>(json!("provider_melted")).unwrap(),
        TransientCause::Unknown
    );
    assert_eq!(
        serde_json::to_value(TransientCause::Overloaded).unwrap(),
        json!("overloaded")
    );
    assert_eq!(
        serde_json::from_value::<TransientCause>(json!("overloaded")).unwrap(),
        TransientCause::Overloaded
    );
    assert_eq!(
        serde_json::to_value(TransientCause::Memory).unwrap(),
        json!("memory")
    );
    assert_eq!(
        serde_json::from_value::<TransientCause>(json!("memory")).unwrap(),
        TransientCause::Memory
    );
    let retry: ModelRetry = serde_json::from_value(json!({
        "attempt": 1,
        "max_attempts": 2,
        "cause": "a_future_cause",
        "error": "later",
        "status": {"state": "a_future_state", "extra": [1, 2]},
    }))
    .unwrap();
    assert_eq!(retry.cause, Some(TransientCause::Unknown));
    assert_eq!(retry.status, ModelRetryStatus::Unknown);
    assert!(!retry.is_live());
}

#[test]
fn older_interrupted_nodes_load_and_failures_round_trip() {
    let old = json!({
        "type": "interrupted_assistant",
        "data": {
            "run_id": RunId::new(),
            "content": [{"type": "text", "text": "partial"}],
            "model": null,
            "usage": null,
            "reason": "Backend: Service Unavailable",
        },
    });
    let payload: NodePayload = serde_json::from_value(old.clone()).unwrap();
    let NodePayload::InterruptedAssistant { failure, .. } = &payload else {
        panic!("expected interrupted output");
    };
    assert_eq!(*failure, None);
    assert_eq!(serde_json::to_value(&payload).unwrap(), old);

    let NodePayload::InterruptedAssistant {
        run_id,
        content,
        model,
        usage,
        reason,
        partial_response,
        ..
    } = payload
    else {
        unreachable!()
    };
    let failed = NodePayload::InterruptedAssistant {
        run_id,
        content,
        model,
        usage,
        reason,
        partial_response,
        failure: Some(AttemptFailure {
            message: "Service Unavailable".into(),
            cause: Some(TransientCause::ServerError),
            retry_attempt: Some(1),
            ..AttemptFailure::default()
        }),
    };
    let value = serde_json::to_value(&failed).unwrap();
    assert_eq!(
        value["data"]["failure"],
        json!({"message": "Service Unavailable", "cause": "server_error", "retry_attempt": 1})
    );
    assert_eq!(
        serde_json::from_value::<NodePayload>(value).unwrap(),
        failed
    );
    let final_failure: AttemptFailure =
        serde_json::from_value(json!({"message": "invalid API key"})).unwrap();
    assert_eq!(final_failure.cause, None);
    assert_eq!(final_failure.retry_attempt, None);
}

#[test]
fn retry_updates_use_tagged_commands() {
    let lease = RunLease {
        run_id: RunId::new(),
        epoch: 2,
    };
    for update in [
        ModelRetryUpdate::Schedule {
            attempt: 1,
            max_attempts: 2,
            delay_ms: 2_000,
            cause: TransientCause::Timeout,
            error: "model response headers timed out".into(),
        },
        ModelRetryUpdate::Begin,
        ModelRetryUpdate::Succeeded,
        ModelRetryUpdate::Fail {
            retry_after_ms: None,
            attempt: 2,
            max_attempts: 2,
            cause: None,
            error: "invalid API key".into(),
            reason: "Authentication: invalid API key".into(),
        },
    ] {
        let command = Command::RecordModelRetry {
            lease,
            update: update.clone(),
        };
        let value = serde_json::to_value(&command).unwrap();
        assert_eq!(value["type"], "record_model_retry");
        assert_eq!(serde_json::from_value::<Command>(value).unwrap(), command);
    }
    assert_eq!(
        serde_json::to_value(ModelRetryUpdate::Begin).unwrap(),
        json!({"type": "begin"})
    );
}

#[test]
fn diagnostics_are_bounded_on_a_character_boundary() {
    assert_eq!(bound_retry_error("short"), "short");
    let long = format!("a{}", "é".repeat(MAX_RETRY_ERROR_BYTES));
    let bounded = bound_retry_error(&long);
    assert!(bounded.len() <= MAX_RETRY_ERROR_BYTES);
    assert_eq!(bounded.len(), MAX_RETRY_ERROR_BYTES - 1);
    assert!(long.starts_with(&bounded));
}

#[test]
fn attempt_failures_carry_the_status_and_provider_code_only_when_known() {
    let older: AttemptFailure =
        serde_json::from_value(serde_json::json!({"message": "overloaded", "cause": "overloaded"}))
            .unwrap();
    assert_eq!(older.status, None);
    assert_eq!(older.provider_code, None);
    let plain = serde_json::to_value(&older).unwrap();
    assert!(plain.get("status").is_none() && plain.get("provider_code").is_none());
    let claude = AttemptFailure {
        status: Some(529),
        provider_code: Some("overloaded_error".into()),
        ..older
    };
    let wire = serde_json::to_value(&claude).unwrap();
    assert_eq!(wire["status"], 529);
    assert_eq!(wire["provider_code"], "overloaded_error");
    assert_eq!(
        serde_json::from_value::<AttemptFailure>(wire).unwrap(),
        claude
    );
}

/// A goal's work item carries the last model failure only when it has one,
/// and a view from an older daemon, without the field, still decodes.
#[test]
fn goal_work_items_carry_the_last_model_failure_only_when_known() {
    let older = json!({
        "id": 1,
        "label": "Fix the parser",
        "consecutive_unchanged": 2,
        "eligible_at": 6_000,
    });
    let item: GoalWorkView = serde_json::from_value(older.clone()).unwrap();
    assert_eq!(item.last_failure, None);
    assert_eq!(serde_json::to_value(&item).unwrap(), older);

    let failed = GoalWorkView {
        last_failure: Some("Service Unavailable (after 2 retries)".into()),
        ..item
    };
    let value = serde_json::to_value(&failed).unwrap();
    assert_eq!(
        value["last_failure"],
        "Service Unavailable (after 2 retries)"
    );
    assert_eq!(
        serde_json::from_value::<GoalWorkView>(value).unwrap(),
        failed
    );
}

#[test]
fn failed_requests_from_older_journals_preserve_their_wire_form() {
    let prior = json!({"attempt":0, "max_attempts":0, "cause":"server_error", "error":"busy",
        "status":{"state":"failed","final_transient":true}});
    let record: ModelRetry = serde_json::from_value(prior.clone()).unwrap();
    assert_eq!(record.retry_not_before(), None);
    assert_eq!(serde_json::to_value(&record).unwrap(), prior);
    let mut with_deadline = prior.clone();
    with_deadline["status"]["retry_not_before"] = json!(42_000);
    let record: ModelRetry = serde_json::from_value(with_deadline.clone()).unwrap();
    assert_eq!(record.retry_not_before(), Some(42_000));
    assert_eq!(serde_json::to_value(record).unwrap(), with_deadline);

    let old = json!({"type":"fail","attempt":0,"max_attempts":0,"cause":"server_error",
        "error":"busy", "reason":"service unavailable"});
    let update: ModelRetryUpdate = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(serde_json::to_value(&update).unwrap(), old);
}
