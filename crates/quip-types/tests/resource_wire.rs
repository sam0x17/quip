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
    assert_eq!(wire["skills"][0]["scope"], "user");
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
fn a_full_inventory_fits_one_frame() {
    // Discovery's limits: 512 skills, 256 prompt templates, 64 prompt and
    // context diagnostics each, and 128 skill diagnostics.
    let path = "p".repeat(1024);
    let diagnostic = ResourceDiagnostic {
        severity: DiagnosticSeverity::Warning,
        path: Some(path.clone()),
        message: "m".repeat(1024),
        collision: Some(ResourceCollision {
            name: "n".repeat(64),
            winner_path: path.clone(),
            loser_path: path.clone(),
        }),
    };
    let inventory = ResourceInventory {
        instructions: vec![path.clone(); 64],
        templates: vec![
            PromptTemplateInfo {
                name: "n".repeat(64),
                description: "d".repeat(1024),
                argument_hint: Some("a".repeat(256)),
                path: path.clone(),
            };
            256
        ],
        diagnostics: vec![format!("{path}: {}", "m".repeat(1024)); 128],
        prompt_diagnostics: vec![diagnostic.clone(); 64],
        context_diagnostics: vec![diagnostic.clone(); 64],
        skills: vec![
            SkillInfo {
                name: "n".repeat(64),
                description: "d".repeat(MAX_SKILL_DESCRIPTION_BYTES),
                path: path.clone(),
                scope: ResourceScope::User,
                package: Some(format!("plugin:{}", "n".repeat(64))),
                model_invocable: true,
            };
            512
        ],
        skill_diagnostics: vec![diagnostic; 128],
        extensions: vec![
            ExtensionInfo {
                name: "n".repeat(64),
                path,
                scope: ResourceScope::User,
            };
            64
        ],
    };
    let response = ServerResponse {
        version: PROTOCOL_VERSION,
        request_id: CommandId::new(),
        result: Ok(ServerResult::SessionResources(inventory)),
    };
    // The frame limit includes the terminating newline.
    let bytes = serde_json::to_vec(&response).unwrap().len() + 1;
    assert!(bytes <= MAX_FRAME_BYTES, "{bytes}");
}
