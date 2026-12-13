use quip_types::*;
use serde_json::json;

#[test]
fn an_error_without_detail_keeps_its_earlier_shape_both_ways() {
    let earlier = json!({"code": "conflict", "message": "chat changed"});
    let error: ProtocolError = serde_json::from_value(earlier.clone()).unwrap();
    assert_eq!(
        error,
        ProtocolError::new(ErrorCode::Conflict, "chat changed")
    );
    assert_eq!(error.detail, None);
    assert_eq!(serde_json::to_value(&error).unwrap(), earlier);
    assert_eq!(error.to_string(), "Conflict: chat changed");
}

#[test]
fn details_name_the_chat_and_the_problem_by_kind() {
    let session_id = SessionId::new();
    let environment = EnvironmentId::new();
    let missing = ProtocolError::new(
        ErrorCode::InvalidRequest,
        "Session cwd does not exist: /gone",
    )
    .with_detail(ErrorDetail::MissingWorkingDirectory {
        session_id,
        cwd: "/project".into(),
        cwd_override: Some("/gone".into()),
    });
    let value = serde_json::to_value(&missing).unwrap();
    assert_eq!(
        value["detail"],
        json!({
            "kind": "missing_working_directory",
            "session_id": session_id,
            "cwd": "/project",
            "cwd_override": "/gone",
        })
    );
    assert_eq!(
        serde_json::from_value::<ProtocolError>(value).unwrap(),
        missing
    );

    let unavailable = ErrorDetail::EnvironmentUnavailable {
        session_id,
        environment: Some(environment),
        problem: EnvironmentProblem::InvalidShell,
    };
    assert_eq!(
        serde_json::to_value(&unavailable).unwrap(),
        json!({
            "kind": "environment_unavailable",
            "session_id": session_id,
            "environment": environment,
            "problem": "invalid_shell",
        })
    );
    let unbound = ErrorDetail::EnvironmentUnavailable {
        session_id,
        environment: None,
        problem: EnvironmentProblem::NotBound,
    };
    assert_eq!(
        serde_json::to_value(&unbound).unwrap(),
        json!({
            "kind": "environment_unavailable",
            "session_id": session_id,
            "problem": "not_bound",
        })
    );
    // A stored directory without an override sends no override field.
    let stored = ErrorDetail::MissingWorkingDirectory {
        session_id,
        cwd: "/project".into(),
        cwd_override: None,
    };
    assert!(
        serde_json::to_value(&stored)
            .unwrap()
            .get("cwd_override")
            .is_none()
    );
}

#[test]
fn kinds_and_problems_from_a_newer_daemon_read_as_unknown() {
    let error: ProtocolError = serde_json::from_value(json!({
        "code": "busy",
        "message": "the journal's disk is full",
        "detail": {"kind": "future_refusal", "area": "journal"},
    }))
    .unwrap();
    assert_eq!(error.detail, Some(ErrorDetail::Unknown));
    assert_eq!(error.message, "the journal's disk is full");
    let detail: ErrorDetail = serde_json::from_value(json!({
        "kind": "environment_unavailable",
        "session_id": SessionId::new(),
        "problem": "revoked",
    }))
    .unwrap();
    assert!(matches!(
        detail,
        ErrorDetail::EnvironmentUnavailable {
            problem: EnvironmentProblem::Unknown,
            ..
        }
    ));
}

#[test]
fn storage_full_is_actionable_without_changing_the_error_code() {
    for (area, name) in [
        (StorageArea::Journal, "journal"),
        (StorageArea::Blobs, "blobs"),
        (StorageArea::Environment, "environment"),
        (StorageArea::Settings, "settings"),
    ] {
        let error = ProtocolError::storage_full(area);
        let value = serde_json::to_value(&error).unwrap();
        assert_eq!(value["code"], "internal");
        assert_eq!(value["detail"], json!({"kind":"storage_full","area":name}));
        assert!(error.message.ends_with("Free space, then retry."));
        assert_eq!(
            serde_json::from_value::<ProtocolError>(value).unwrap(),
            error
        );
    }
    let unknown: ErrorDetail =
        serde_json::from_value(json!({"kind":"storage_full","area":"future"})).unwrap();
    assert_eq!(
        unknown,
        ErrorDetail::StorageFull {
            area: StorageArea::Other
        }
    );
}
