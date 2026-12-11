use quip_types::*;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::fmt::Debug;

fn round_trip<T: serde::Serialize + DeserializeOwned + PartialEq + Debug>(value: &T) -> Value {
    let wire = serde_json::to_value(value).unwrap();
    assert_eq!(&serde_json::from_value::<T>(wire.clone()).unwrap(), value);
    wire
}

fn frame_bytes(result: ServerResult) -> usize {
    let response = ServerResponse {
        version: PROTOCOL_VERSION,
        request_id: CommandId::new(),
        result: Ok(result),
    };
    // The frame limit includes the terminating newline.
    serde_json::to_vec(&response).unwrap().len() + 1
}

fn resource(name: &str, state: ResourceTrustState, admitted: bool) -> ProjectResourceInfo {
    ProjectResourceInfo {
        id: format!("mcp/{name}"),
        kind: ProjectResourceKind::McpStdio,
        name: name.into(),
        source: ".quip/mcp.json".into(),
        summary: "./server.sh --stdio".into(),
        state,
        admitted,
    }
}

fn view(session_id: SessionId) -> ProjectTrustView {
    ProjectTrustView {
        session_id,
        root: "/Users/sam/workspace/foo".into(),
        parent: Some("/Users/sam/workspace".into()),
        saved: Some(SavedTrustDecision {
            path: "/Users/sam/workspace".into(),
            trusted: true,
            inherited: true,
        }),
        session_grant: None,
        folder: FolderDecision {
            trusted: true,
            source: DecisionSource::Inherited {
                path: "/Users/sam/workspace".into(),
            },
        },
        effective_trusted: true,
        child_of: None,
        policy: DefaultProjectTrust::Ask,
        prompt: Some(TrustPromptReason::Changed),
        manifest_digest: format!("sha256:{}", "0".repeat(64)),
        resources: vec![
            resource("docs", ResourceTrustState::Approved, true),
            resource(
                "notes",
                ResourceTrustState::Changed {
                    parts: vec![ChangedPart::Executable, ChangedPart::Referenced],
                },
                false,
            ),
            ProjectResourceInfo {
                id: "extension/lint".into(),
                kind: ProjectResourceKind::Extension,
                name: "lint".into(),
                source: ".quip/extensions/lint".into(),
                summary: ".quip/extensions/lint".into(),
                state: ResourceTrustState::New,
                admitted: false,
            },
        ],
        omitted_resources: 0,
        diagnostics: vec![".quip/settings.json: legacy project settings are not used".into()],
        store_problem: None,
    }
}

#[test]
fn trust_settings_and_states_keep_their_wire_names() {
    assert_eq!(DefaultProjectTrust::default(), DefaultProjectTrust::Ask);
    for (policy, expected, is_ask) in [
        (DefaultProjectTrust::Ask, "ask", true),
        (DefaultProjectTrust::Always, "always", false),
        (DefaultProjectTrust::Never, "never", false),
    ] {
        assert_eq!(round_trip(&policy), json!(expected));
        assert_eq!(policy.is_ask(), is_ask);
    }
    assert_eq!(ResourceSource::default(), ResourceSource::Global);
    for (source, expected) in [
        (ResourceSource::Global, "global"),
        (ResourceSource::Project, "project"),
    ] {
        assert_eq!(round_trip(&source), json!(expected));
        assert_eq!(source.is_global(), expected == "global");
    }
    for (kind, expected) in [
        (ProjectResourceKind::McpStdio, "mcp_stdio"),
        (ProjectResourceKind::McpHttp, "mcp_http"),
        (ProjectResourceKind::Extension, "extension"),
        (ProjectResourceKind::Hook, "hook"),
    ] {
        assert_eq!(round_trip(&kind), json!(expected));
    }
    for (reason, expected) in [
        (TrustPromptReason::FirstSeen, "first_seen"),
        (TrustPromptReason::Changed, "changed"),
    ] {
        assert_eq!(round_trip(&reason), json!(expected));
    }

    let states = [
        (ResourceTrustState::Approved, json!({"state": "approved"})),
        (ResourceTrustState::New, json!({"state": "new"})),
        (
            ResourceTrustState::Changed {
                parts: vec![
                    ChangedPart::Definition,
                    ChangedPart::Executable,
                    ChangedPart::Referenced,
                ],
            },
            json!({"state": "changed", "parts": ["definition", "executable", "referenced"]}),
        ),
        (
            ResourceTrustState::Invalid {
                reason: "define authenticated servers in ~/.quip/settings.toml".into(),
            },
            json!({
                "state": "invalid",
                "reason": "define authenticated servers in ~/.quip/settings.toml",
            }),
        ),
        (ResourceTrustState::Disabled, json!({"state": "disabled"})),
    ];
    for (state, expected) in states {
        assert_eq!(round_trip(&state), expected);
    }

    let sources = [
        (DecisionSource::Grant, json!({"type": "grant"})),
        (
            DecisionSource::Record {
                path: "/work/foo".into(),
            },
            json!({"type": "record", "path": "/work/foo"}),
        ),
        (
            DecisionSource::Inherited {
                path: "/work".into(),
            },
            json!({"type": "inherited", "path": "/work"}),
        ),
        (DecisionSource::Policy, json!({"type": "policy"})),
        (DecisionSource::Undecided, json!({"type": "undecided"})),
    ];
    for (source, expected) in sources {
        assert_eq!(round_trip(&source), expected);
    }
    let undecided = FolderDecision {
        trusted: false,
        source: DecisionSource::Undecided,
    };
    assert_eq!(
        round_trip(&undecided),
        json!({"trusted": false, "source": {"type": "undecided"}})
    );
}

#[test]
fn trust_requests_and_views_keep_their_wire_tags() {
    let session_id = SessionId::new();
    let request = ClientAction::GetProjectTrust { session_id };
    let wire = serde_json::to_value(&request).unwrap();
    assert_eq!(
        wire,
        json!({"type": "get_project_trust", "data": {"session_id": session_id}})
    );
    let ClientAction::GetProjectTrust {
        session_id: decoded,
    } = serde_json::from_value(wire).unwrap()
    else {
        panic!("expected a trust request");
    };
    assert_eq!(decoded, session_id);

    let digest = format!("sha256:{}", "a".repeat(64));
    for (choice, expected, approves) in [
        (ProjectTrustChoice::Trust, "trust", true),
        (ProjectTrustChoice::TrustParent, "trust_parent", true),
        (ProjectTrustChoice::TrustSession, "trust_session", true),
        (ProjectTrustChoice::Untrust, "untrust", false),
        (ProjectTrustChoice::UntrustSession, "untrust_session", false),
    ] {
        assert_eq!(choice.approves_resources(), approves);
        let update = ProjectTrustUpdate {
            session_id,
            choice,
            root: "/Users/sam/workspace/foo".into(),
            expected_manifest_digest: digest.clone(),
        };
        let wire =
            serde_json::to_value(ClientAction::SetProjectTrust(Box::new(update.clone()))).unwrap();
        assert_eq!(
            wire,
            json!({
                "type": "set_project_trust",
                "data": {
                    "session_id": session_id,
                    "choice": expected,
                    "root": "/Users/sam/workspace/foo",
                    "expected_manifest_digest": digest,
                },
            })
        );
        let ClientAction::SetProjectTrust(decoded) = serde_json::from_value(wire.clone()).unwrap()
        else {
            panic!("expected a trust choice");
        };
        assert_eq!(*decoded, update);

        // The digest cannot name the folder the user reviewed, so a choice
        // without it is not a choice.
        let mut unnamed = wire;
        unnamed["data"].as_object_mut().unwrap().remove("root");
        let error = serde_json::from_value::<ClientAction>(unnamed).unwrap_err();
        assert!(
            error.to_string().contains("missing field `root`"),
            "{error}"
        );
    }

    // Clients and daemons built apart share these names at one protocol
    // version, so the whole view is pinned, not only round-tripped.
    let view = view(session_id);
    let result = ServerResult::ProjectTrust(Box::new(view.clone()));
    let wire = serde_json::to_value(&result).unwrap();
    assert_eq!(
        wire,
        json!({
            "type": "project_trust",
            "data": {
                "session_id": session_id,
                "root": "/Users/sam/workspace/foo",
                "parent": "/Users/sam/workspace",
                "saved": {"path": "/Users/sam/workspace", "trusted": true, "inherited": true},
                "session_grant": null,
                "folder": {
                    "trusted": true,
                    "source": {"type": "inherited", "path": "/Users/sam/workspace"},
                },
                "effective_trusted": true,
                "child_of": null,
                "policy": "ask",
                "prompt": "changed",
                "manifest_digest": format!("sha256:{}", "0".repeat(64)),
                "resources": [
                    {
                        "id": "mcp/docs",
                        "kind": "mcp_stdio",
                        "name": "docs",
                        "source": ".quip/mcp.json",
                        "summary": "./server.sh --stdio",
                        "state": {"state": "approved"},
                        "admitted": true,
                    },
                    {
                        "id": "mcp/notes",
                        "kind": "mcp_stdio",
                        "name": "notes",
                        "source": ".quip/mcp.json",
                        "summary": "./server.sh --stdio",
                        "state": {"state": "changed", "parts": ["executable", "referenced"]},
                        "admitted": false,
                    },
                    {
                        "id": "extension/lint",
                        "kind": "extension",
                        "name": "lint",
                        "source": ".quip/extensions/lint",
                        "summary": ".quip/extensions/lint",
                        "state": {"state": "new"},
                        "admitted": false,
                    },
                ],
                "omitted_resources": 0,
                "diagnostics": [".quip/settings.json: legacy project settings are not used"],
                "store_problem": null,
            },
        })
    );
    let ServerResult::ProjectTrust(decoded) = serde_json::from_value(wire).unwrap() else {
        panic!("expected a trust view");
    };
    assert_eq!(*decoded, view);

    // A child's view names its root chat and has no saved decision or grant.
    let child_of = SessionId::new();
    let child = ProjectTrustView {
        saved: None,
        session_grant: None,
        child_of: Some(child_of),
        prompt: None,
        ..view.clone()
    };
    let wire = round_trip(&child);
    assert_eq!(wire["child_of"], json!(child_of));
    assert_eq!(
        (&wire["saved"], &wire["prompt"]),
        (&Value::Null, &Value::Null)
    );

    // The optional fields that the view above leaves empty.
    let granted = ProjectTrustView {
        session_grant: Some(false),
        parent: None,
        omitted_resources: 3,
        store_problem: Some(
            "trust store is invalid; move it aside: /state/trust/projects.json".into(),
        ),
        ..view
    };
    let wire = round_trip(&granted);
    assert_eq!(
        (
            &wire["session_grant"],
            &wire["parent"],
            &wire["omitted_resources"],
            &wire["store_problem"],
        ),
        (
            &json!(false),
            &Value::Null,
            &json!(3),
            &json!("trust store is invalid; move it aside: /state/trust/projects.json"),
        )
    );
}

#[test]
fn status_rows_read_across_the_project_fields_in_both_directions() {
    // Rows from a daemon that predates project trust are global ones, and a
    // global row is written exactly as before.
    let mcp = json!({
        "name": "notes",
        "transport": "stdio",
        "enabled": true,
        "connected_sessions": 1,
        "last_error": null,
    });
    let row: McpServerStatus = serde_json::from_value(mcp.clone()).unwrap();
    assert_eq!(row.source, ResourceSource::Global);
    assert_eq!(row.project_root, None);
    assert_eq!(serde_json::to_value(&row).unwrap(), mcp);
    let project = McpServerStatus {
        source: ResourceSource::Project,
        project_root: Some("/work/foo".into()),
        ..row
    };
    let wire = round_trip(&project);
    assert_eq!(wire["source"], "project");
    assert_eq!(wire["project_root"], "/work/foo");

    let extension = json!({
        "name": "lint",
        "enabled": true,
        "running_sessions": 0,
        "identity": null,
        "tools": [],
        "commands": [],
        "panels": [],
        "last_error": null,
    });
    let row: ExtensionStatus = serde_json::from_value(extension.clone()).unwrap();
    assert_eq!(row.source, ResourceSource::Global);
    assert_eq!(row.project_root, None);
    assert_eq!(serde_json::to_value(&row).unwrap(), extension);
    let project = ExtensionStatus {
        source: ResourceSource::Project,
        project_root: Some("/work/foo".into()),
        ..row
    };
    let wire = round_trip(&project);
    assert_eq!(wire["source"], "project");
    assert_eq!(wire["project_root"], "/work/foo");
}

#[test]
fn project_extensions_reach_the_listing_only_through_the_inventory() {
    // The command list keeps its two fields: the `[Extensions]` section is
    // drawn from the inventory, where an admitted project extension is a
    // `project` entry.
    assert_eq!(
        serde_json::to_value(ExtensionCommandList::default()).unwrap(),
        json!({"commands": [], "diagnostics": []})
    );
    let inventory = ResourceInventory {
        extensions: vec![
            ExtensionInfo {
                name: "hello".into(),
                path: "/usr/local/bin/quip-hello-extension".into(),
                scope: ResourceScope::User,
            },
            ExtensionInfo {
                name: "lint".into(),
                path: "/work/foo/.quip/extensions/lint".into(),
                scope: ResourceScope::Project,
            },
        ],
        ..ResourceInventory::default()
    };
    let wire = round_trip(&inventory);
    assert_eq!(wire["extensions"][1]["scope"], "project");
}

#[test]
fn a_full_view_fits_one_frame() {
    // Every resource and diagnostic the view may carry, each with long text,
    // fits a frame with a wide margin.
    let long = "p".repeat(4096);
    let mut view = view(SessionId::new());
    view.root = long.clone();
    view.parent = Some(long.clone());
    view.store_problem = Some(long.clone());
    view.resources = (0..MAX_PROJECT_TRUST_RESOURCES)
        .map(|index| ProjectResourceInfo {
            id: format!("mcp/{index}{long}"),
            kind: ProjectResourceKind::McpStdio,
            name: format!("{index}{long}"),
            source: long.clone(),
            summary: "s".repeat(MAX_PROJECT_RESOURCE_SUMMARY_BYTES),
            state: ResourceTrustState::Invalid {
                reason: long.clone(),
            },
            admitted: false,
        })
        .collect();
    view.omitted_resources = u32::MAX;
    view.diagnostics = vec![long; MAX_PROJECT_TRUST_DIAGNOSTICS];
    let bytes = frame_bytes(ServerResult::ProjectTrust(Box::new(view)));
    assert!(bytes * 4 < MAX_FRAME_BYTES, "{bytes}");
}
