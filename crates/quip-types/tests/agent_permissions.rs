use quip_types::{AgentFileAccess, AgentPermissionRequest, AgentPermissions, AgentSpawnArgs};
use serde_json::json;

const NO_SHELL: AgentPermissions = AgentPermissions {
    shell: false,
    ..AgentPermissions::FULL
};

fn request(value: serde_json::Value) -> AgentPermissionRequest {
    serde_json::from_value(value).unwrap()
}

/// A complete request reads and writes as the permissions do, so `quip agent
/// spawn` and stored `agent_spawn` arguments read as before.
#[test]
fn a_complete_request_reads_and_writes_as_the_permissions() {
    for permissions in [AgentPermissions::FULL, AgentPermissions::RESEARCH, NO_SHELL] {
        let complete = AgentPermissionRequest::from(permissions);
        assert_eq!(
            serde_json::to_value(complete).unwrap(),
            serde_json::to_value(permissions).unwrap()
        );
        let read = request(serde_json::to_value(permissions).unwrap());
        assert_eq!(read, complete);
        assert_eq!(read.within(AgentPermissions::RESEARCH), permissions);
        assert!(read.matches(permissions));
    }
    let args: AgentSpawnArgs = serde_json::from_value(json!({
        "objective": "Inspect the fixture.",
        "name": null,
        "model": null,
        "workspace": "shared",
        "permissions": {"files": "read", "shell": false, "browser": true, "spawn": true},
    }))
    .unwrap();
    assert_eq!(
        args.permissions,
        Some(AgentPermissionRequest::from(AgentPermissions::RESEARCH))
    );
    assert!(serde_json::from_value::<AgentPermissionRequest>(json!({"net": true})).is_err());
}

/// Each field a request leaves out keeps the limit's, and leaving out the
/// shell under narrower file access gives none.
#[test]
fn a_partial_request_takes_the_fields_it_leaves_out_from_the_limit() {
    assert_eq!(
        request(json!({})).within(AgentPermissions::FULL),
        AgentPermissions::FULL
    );
    assert_eq!(
        request(json!({"shell": false})).within(AgentPermissions::FULL),
        NO_SHELL
    );
    assert_eq!(
        request(json!({"spawn": false})).within(AgentPermissions::RESEARCH),
        AgentPermissions {
            spawn: false,
            ..AgentPermissions::RESEARCH
        }
    );
    assert_eq!(
        request(json!({"files": "read"})).within(AgentPermissions::FULL),
        AgentPermissions::RESEARCH
    );
    // A shell named outright is kept, for the checks to refuse.
    assert_eq!(
        request(json!({"files": "read", "shell": true})).within(AgentPermissions::FULL),
        AgentPermissions {
            files: AgentFileAccess::Read,
            ..AgentPermissions::FULL
        }
    );
    let partial = request(json!({"shell": false}));
    assert_eq!(
        serde_json::to_value(partial).unwrap(),
        json!({"shell": false})
    );
    assert!(partial.matches(NO_SHELL) && partial.matches(AgentPermissions::RESEARCH));
    assert!(!partial.matches(AgentPermissions::FULL));
}

#[test]
fn a_summary_names_what_full_access_would_add() {
    assert_eq!(AgentPermissions::FULL.summary(), "full access");
    assert_eq!(
        AgentPermissions::RESEARCH.summary(),
        "read files, no shell commands"
    );
    assert_eq!(NO_SHELL.summary(), "no shell commands");
    assert_eq!(
        AgentPermissions {
            files: AgentFileAccess::None,
            shell: false,
            browser: false,
            spawn: false,
        }
        .summary(),
        "no file access, no shell commands, no browser tools, no sub-agents"
    );
}
