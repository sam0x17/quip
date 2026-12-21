use quip_types::*;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::fmt::Debug;

fn round_trip<T: serde::Serialize + DeserializeOwned + PartialEq + Debug>(value: &T) -> Value {
    let wire = serde_json::to_value(value).unwrap();
    assert_eq!(&serde_json::from_value::<T>(wire.clone()).unwrap(), value);
    wire
}

#[test]
fn inventories_read_across_the_added_fields_in_both_directions() {
    let legacy = json!({
        "instructions": ["/work/AGENTS.md"],
        "templates": [{
            "name": "review",
            "description": "Review a change",
            "argument_hint": null,
            "path": "/work/.quip/prompts/review.md",
        }],
        "diagnostics": ["/work/.quip/prompts/bad.md: invalid front matter"],
    });
    let read: ResourceInventory = serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(read.templates[0].name, "review");
    assert_eq!(read.templates[0].scope, None);
    assert!(read.skills.is_empty() && read.extensions.is_empty());
    assert!(read.prompt_diagnostics.is_empty() && read.context_diagnostics.is_empty());
    assert!(read.skill_diagnostics.is_empty());
    // Without the new entries a newer daemon writes exactly what an older one did.
    assert_eq!(serde_json::to_value(&read).unwrap(), legacy);

    #[derive(Debug, Deserialize, PartialEq)]
    struct OlderTemplate {
        name: String,
        description: String,
        argument_hint: Option<String>,
        path: String,
    }
    #[derive(Debug, Deserialize, PartialEq)]
    struct OlderInventory {
        instructions: Vec<String>,
        templates: Vec<OlderTemplate>,
        diagnostics: Vec<String>,
    }
    let warning = |message: &str| ResourceDiagnostic {
        severity: DiagnosticSeverity::Warning,
        path: Some("/work/.quip/prompts/bad.md".into()),
        message: message.into(),
        collision: None,
    };
    let full = ResourceInventory {
        templates: vec![PromptTemplateInfo {
            scope: Some(ResourceScope::Project),
            ..read.templates[0].clone()
        }],
        prompt_diagnostics: vec![warning("invalid front matter")],
        context_diagnostics: vec![ResourceDiagnostic {
            severity: DiagnosticSeverity::Error,
            path: None,
            message: "settings.toml error: expected a table".into(),
            collision: None,
        }],
        skills: vec![SkillInfo {
            name: "fix-slop".into(),
            description: "Strip tells from prose".into(),
            path: "/home/user/.claude/plugins/writing/skills/fix-slop/SKILL.md".into(),
            scope: ResourceScope::User,
            package: Some("plugin:writing".into()),
            model_invocable: true,
        }],
        skill_diagnostics: vec![ResourceDiagnostic {
            severity: DiagnosticSeverity::Warning,
            path: Some("/home/user/.codex/skills/fix-slop/SKILL.md".into()),
            message: "duplicate skill name".into(),
            collision: Some(ResourceCollision {
                name: "fix-slop".into(),
                winner_path: "/home/user/.claude/plugins/writing/skills/fix-slop/SKILL.md".into(),
                loser_path: "/home/user/.codex/skills/fix-slop/SKILL.md".into(),
            }),
        }],
        extensions: vec![ExtensionInfo {
            name: "hello".into(),
            path: "/usr/local/bin/quip-hello-extension".into(),
            scope: ResourceScope::User,
        }],
        ..read
    };
    let wire = round_trip(&full);
    assert_eq!(wire["templates"][0]["scope"], "project");
    assert_eq!(wire["skills"][0]["scope"], "user");
    assert_eq!(wire["skills"][0]["package"], "plugin:writing");
    assert_eq!(wire["skill_diagnostics"][0]["severity"], "warning");
    assert_eq!(wire["context_diagnostics"][0]["severity"], "error");
    for (scope, expected) in [
        (ResourceScope::Project, "project"),
        (ResourceScope::User, "user"),
        (ResourceScope::Path, "path"),
    ] {
        assert_eq!(round_trip(&scope), json!(expected));
    }
    let older: OlderInventory = serde_json::from_value(wire).unwrap();
    assert_eq!(older, serde_json::from_value(legacy).unwrap());
}

#[test]
fn unpackaged_skills_accept_null_and_omit_the_package_on_attach() {
    let old = json!({
        "name": "review",
        "description": "Review a change",
        "path": "/skills/review/SKILL.md",
        "scope": "user",
        "package": null,
        "model_invocable": true,
    });
    let skill: SkillInfo = serde_json::from_value(old).unwrap();
    assert!(skill.package.is_none());
    let wire = round_trip(&skill);
    assert!(wire.get("package").is_none());

    // The original reader used an ordinary Option without a serde default.
    #[derive(Deserialize)]
    struct PreviousSkill {
        package: Option<String>,
    }
    let previous: PreviousSkill = serde_json::from_value(wire).unwrap();
    assert!(previous.package.is_none());
}

/// A path of control characters, which JSON writes as six bytes each.
fn escaped(bytes: usize) -> String {
    "\u{1}".repeat(bytes)
}

fn wire_bytes(value: &impl serde::Serialize) -> usize {
    serde_json::to_vec(value).unwrap().len()
}

#[test]
fn todays_inventory_stays_within_the_budget_at_discoverys_caps() {
    // quip-tools discovery bounds the fields a daemon fills today:
    // instruction sections to 128 KiB of JSON, path included; template
    // metadata to 1 MiB of JSON; and context and prompt warnings together to
    // 64 entries of any length. A Linux path can be 4 KiB, and a collision
    // warning names two paths.
    let path = escaped(4096);
    let template = PromptTemplateInfo {
        name: escaped(64),
        description: escaped(1024),
        argument_hint: Some(escaped(256)),
        path: path.clone(),
        scope: Some(ResourceScope::Project),
    };
    let templates = (1024 * 1024) / wire_bytes(&template);
    let inventory = ResourceInventory {
        instructions: vec![path.clone(); (128 * 1024) / wire_bytes(&path)],
        templates: vec![template; templates],
        diagnostics: vec![
            format!(
                "{path}: prompt /{} already loaded from {path}",
                escaped(255)
            );
            64
        ],
        ..ResourceInventory::default()
    };
    let bytes = wire_bytes(&inventory);
    assert!(bytes > 4 * 1024 * 1024, "{bytes}");
    assert!(bytes <= MAX_RESOURCE_INVENTORY_BYTES, "{bytes}");
}

#[test]
fn an_inventory_at_the_budget_fits_one_frame() {
    // Skill and skill diagnostic entries big enough to reach the budget.
    let diagnostic = ResourceDiagnostic {
        severity: DiagnosticSeverity::Warning,
        path: Some(escaped(4096)),
        message: escaped(1024),
        collision: Some(ResourceCollision {
            name: escaped(255),
            winner_path: escaped(4096),
            loser_path: escaped(4096),
        }),
    };
    let entries = MAX_RESOURCE_INVENTORY_BYTES / wire_bytes(&diagnostic);
    let mut inventory = ResourceInventory {
        skill_diagnostics: vec![diagnostic; entries],
        ..ResourceInventory::default()
    };
    // Fill the rest with ASCII so the inventory lands just under the budget.
    let fill = MAX_RESOURCE_INVENTORY_BYTES - wire_bytes(&inventory);
    inventory.instructions = vec!["i".repeat(fill - 64)];
    let bytes = wire_bytes(&inventory);
    assert!(bytes <= MAX_RESOURCE_INVENTORY_BYTES, "{bytes}");
    assert!(bytes > MAX_RESOURCE_INVENTORY_BYTES - 128, "{bytes}");
    let response = ServerResponse {
        version: PROTOCOL_VERSION,
        request_id: CommandId::new(),
        result: Ok(ServerResult::SessionResources(inventory)),
    };
    // The frame limit includes the terminating newline.
    let bytes = wire_bytes(&response) + 1;
    assert!(bytes <= MAX_FRAME_BYTES, "{bytes}");
    // A reload's settings status and MCP outcome fit in the remainder.
    assert!(MAX_FRAME_BYTES - bytes >= 1024 * 1024, "{bytes}");
}

#[test]
fn reload_requests_and_outcomes_keep_their_wire_tags() {
    let session_id = SessionId::new();
    let request =
        serde_json::to_value(ClientAction::ReloadSessionResources { session_id }).unwrap();
    assert_eq!(
        request,
        json!({"type": "reload_session_resources", "data": {"session_id": session_id}})
    );
    assert!(matches!(
        serde_json::from_value(request).unwrap(),
        ClientAction::ReloadSessionResources { session_id: read } if read == session_id
    ));
    let reason = "MCP servers were not restarted because a turn is running. Run /reload again after it finishes.";
    for (outcome, expected) in [
        (McpReload::Restarted, json!({"outcome": "restarted"})),
        (
            McpReload::NotRestarted {
                reason: reason.into(),
            },
            json!({"outcome": "not_restarted", "detail": {"reason": reason}}),
        ),
        (McpReload::Unavailable, json!({"outcome": "unavailable"})),
    ] {
        assert_eq!(round_trip(&outcome), expected);
    }

    let reload = ResourceReload {
        inventory: ResourceInventory {
            instructions: vec!["/work/AGENTS.md".into()],
            ..ResourceInventory::default()
        },
        mcp: McpReload::Restarted,
        settings: Default::default(),
    };
    let wire =
        serde_json::to_value(ServerResult::ResourcesReloaded(Box::new(reload.clone()))).unwrap();
    assert_eq!(
        wire,
        json!({"type": "resources_reloaded", "data": {
            "inventory": {
                "instructions": ["/work/AGENTS.md"],
                "templates": [],
                "diagnostics": [],
            },
            "mcp": {"outcome": "restarted"},
        }})
    );
    let ServerResult::ResourcesReloaded(read) = serde_json::from_value(wire).unwrap() else {
        panic!("expected reloaded resources");
    };
    assert_eq!(*read, reload);
}

#[test]
fn a_reload_at_the_inventory_budget_fits_one_frame() {
    let mut inventory = ResourceInventory {
        instructions: vec![
            escaped(4096);
            MAX_RESOURCE_INVENTORY_BYTES / wire_bytes(&escaped(4096))
        ],
        ..ResourceInventory::default()
    };
    inventory.instructions.pop();
    assert!(wire_bytes(&inventory) <= MAX_RESOURCE_INVENTORY_BYTES);
    let response = ServerResponse {
        version: PROTOCOL_VERSION,
        request_id: CommandId::new(),
        result: Ok(ServerResult::ResourcesReloaded(Box::new(ResourceReload {
            inventory,
            mcp: McpReload::NotRestarted {
                reason: escaped(4096),
            },
            settings: Default::default(),
        }))),
    };
    // The frame limit includes the terminating newline.
    let bytes = wire_bytes(&response) + 1;
    assert!(bytes <= MAX_FRAME_BYTES, "{bytes}");
}

/// The note that ends a shortened list keeps the text older clients show,
/// and reads back as the count it carries; any other warning is no note.
#[test]
fn omission_notes_keep_their_text_and_read_back() {
    let notes = [
        (
            OmissionNote::Skills(1),
            "1 more skill was left out of the listing.",
        ),
        (
            OmissionNote::Skills(7),
            "7 more skills were left out of the listing.",
        ),
        (OmissionNote::Warnings(1), "1 more warning was left out."),
        (
            OmissionNote::Warnings(70),
            "70 more warnings were left out.",
        ),
    ];
    for (note, message) in notes {
        let diagnostic = note.diagnostic();
        assert_eq!(
            round_trip(&diagnostic),
            json!({
                "severity": "warning",
                "path": null,
                "message": message,
                "collision": null,
            })
        );
        assert_eq!(OmissionNote::parse(&diagnostic), Some(note));
    }
    let warning = |message: &str| ResourceDiagnostic {
        severity: DiagnosticSeverity::Warning,
        path: None,
        message: message.into(),
        collision: None,
    };
    for other in [
        warning("skill index exceeds 2 MiB"),
        warning("1 more warnings were left out."),
        warning("2 more warning was left out."),
        warning("x more warnings were left out."),
        warning(" more warnings were left out."),
        warning("+3 more warnings were left out."),
        warning("3 more warnings were left out"),
        ResourceDiagnostic {
            path: Some("/work/SKILL.md".into()),
            ..warning("3 more warnings were left out.")
        },
        ResourceDiagnostic {
            severity: DiagnosticSeverity::Error,
            ..warning("3 more warnings were left out.")
        },
    ] {
        assert_eq!(OmissionNote::parse(&other), None, "{other:?}");
    }
}
