use quip_types::{
    AgentPermissions, AgentRecord, AgentSpawnArgs, AgentWorkspace, BranchId, ContextRequest,
    SessionId, SpawnAgent, validate_agent_model_options,
};
use serde_json::{from_value, json, to_value};

#[test]
fn spawn_context_has_one_string_grammar_and_is_absent_on_old_commands() {
    let mut args: AgentSpawnArgs = from_value(json!({"objective": "Read"})).unwrap();
    assert_eq!(args.context, None);
    assert!(to_value(&args).unwrap().get("context").is_none());
    for (wire, request) in [
        ("default", ContextRequest::Default),
        ("full", ContextRequest::Full),
        ("10000", ContextRequest::Tokens(10_000)),
        ("1048576", ContextRequest::Tokens(1_048_576)),
        ("9999999", ContextRequest::Tokens(9_999_999)),
    ] {
        args.context = Some(request);
        let value = to_value(&args).unwrap();
        assert_eq!(value["context"], wire);
        assert_eq!(from_value::<AgentSpawnArgs>(value).unwrap(), args);
    }
    for invalid in [
        "max",
        "full ",
        "9999",
        "065536",
        "1.2e5",
        "+64000",
        "10000000",
        "１２３４５",
    ] {
        assert!(from_value::<ContextRequest>(json!(invalid)).is_err());
    }
    assert!(from_value::<ContextRequest>(json!(65536)).is_err());
}

#[test]
fn legacy_spawns_keep_the_same_command_bytes_and_new_requests_preserve_model_options() {
    let old = json!({
        "id": SessionId::new(),
        "parent_id": SessionId::new(),
        "branch_id": BranchId::new(),
        "parent_goal": null,
        "name": "Reviewer",
        "objective": "Review the plan",
        "model": null,
        "permissions": AgentPermissions::RESEARCH,
        "workspace": AgentWorkspace::Research,
    });
    let bytes = serde_json::to_vec(&old).unwrap();
    let mut request: SpawnAgent = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(serde_json::to_vec(&request).unwrap(), bytes);
    request.model = Some("fable".into());
    request.effort = Some("max".into());
    request.reason = Some("An independent review".into());
    let wire = to_value(&request).unwrap();
    assert_eq!(wire["effort"], "max");
    assert_eq!(wire["reason"], "An independent review");
    assert!(wire.get("context").is_none());
    assert_eq!(from_value::<SpawnAgent>(wire).unwrap(), request);

    let mut args: AgentSpawnArgs = from_value(json!({"objective":"Review the plan"})).unwrap();
    let old = to_value(&args).unwrap();
    assert!(old.get("effort").is_none() && old.get("reason").is_none());
    args.effort = request.effort;
    args.reason = request.reason;
    assert_eq!(
        from_value::<AgentSpawnArgs>(to_value(&args).unwrap()).unwrap(),
        args
    );
}

#[test]
fn child_approval_marker_is_absent_on_legacy_records_and_survives_restart() {
    let parent = SessionId::new();
    let mut record: AgentRecord = from_value(json!({
        "id": SessionId::new(), "parent_id": parent, "root_id": parent,
        "branch_id": BranchId::new(), "depth": 1, "objective": "Read",
        "model": "test", "permissions": AgentPermissions::RESEARCH,
        "workspace": AgentWorkspace::Research, "state": "pending",
        "revision": 1, "created_at": 1, "updated_at": 1,
    }))
    .unwrap();
    assert!(!record.model_approval_required);
    assert!(
        to_value(&record)
            .unwrap()
            .get("model_approval_required")
            .is_none()
    );
    record.model_approval_required = true;
    assert_eq!(
        from_value::<AgentRecord>(to_value(&record).unwrap()).unwrap(),
        record
    );
}

#[test]
fn spawn_effort_and_reason_are_bounded_even_for_direct_calls() {
    let effort = "x".repeat(AgentSpawnArgs::MAX_EFFORT_CHARS);
    let reason = "é".repeat(AgentSpawnArgs::MAX_REASON_CHARS);
    assert_eq!(validate_agent_model_options(None, None), Ok(()));
    assert_eq!(
        validate_agent_model_options(Some(&effort), Some(&reason)),
        Ok(())
    );
    for invalid in ["", " ", "x high", "x\u{1b}", &format!("{effort}x")] {
        assert!(validate_agent_model_options(Some(invalid), None).is_err());
    }
    for invalid in ["", " ", "a\nb", "x\0", &format!("{reason}x")] {
        assert!(validate_agent_model_options(None, Some(invalid)).is_err());
    }
}
