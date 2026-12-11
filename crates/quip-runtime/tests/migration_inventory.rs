#![cfg(feature = "server")]

use quip_agent::context::{IssueKind, legacy::LegacyImportLimits};
use quip_models::catalog::MODEL_CATALOG;
use quip_runtime::migration::{
    AGENT_DIR, InventoryError, InventoryLimits, LegacySource, SettingsSourceKind, SourceProblem,
};
use serde_json::json;
use std::{
    ffi::OsString,
    fs,
    os::unix::{ffi::OsStringExt, fs::symlink},
    path::Path,
};

const TRANSCRIPT: &str = "synthetic private transcript";
const PRIVATE_SETTINGS: &str = "synthetic private settings";
const PRIVATE_ENTRY_TYPE: &str = "synthetic-unknown-entry-payload";

fn source(root: &Path) -> LegacySource {
    let source = LegacySource {
        runtime: root.join("legacy runtime"),
        config: root.join("old config"),
    };
    fs::create_dir_all(source.runtime.join(AGENT_DIR).join("sessions/project")).unwrap();
    fs::create_dir_all(&source.config).unwrap();
    source
}

fn header(id: &str, cwd: &Path) -> String {
    format!(
        "{}\n",
        json!({"type":"session","version":3,"id":id,"timestamp":"2026-03-06T12:00:00Z","cwd":cwd})
    )
}

fn transcript(id: &str, cwd: &Path, text: &str) -> String {
    format!(
        "{}{}\n",
        header(id, cwd),
        json!({
            "type": "message", "id": "m1", "parentId": null,
            "timestamp": "2026-03-06T12:00:00Z",
            "message": {"role":"user","content":[{"type":"text","text":text}]}
        })
    )
}

#[test]
fn inventory_coalesces_exact_copies_and_reports_distinct_source_revisions() {
    let temp = tempfile::tempdir().unwrap();
    let source = source(temp.path());
    let sessions = source.runtime.join(AGENT_DIR).join("sessions");
    let original = transcript("source-id", temp.path(), TRANSCRIPT);
    fs::write(sessions.join("project/a.jsonl"), &original).unwrap();
    fs::write(sessions.join("project/alias.jsonl"), &original).unwrap();
    fs::write(
        sessions.join("project/b.jsonl"),
        transcript("source-id", temp.path(), "divergent revision"),
    )
    .unwrap();
    fs::write(
        sessions.join("empty.jsonl"),
        header("empty", &temp.path().join("missing cwd")),
    )
    .unwrap();

    let alias = temp.path().join("previous-runtime");
    symlink(&source.runtime, &alias).unwrap();
    let alias = LegacySource {
        runtime: alias,
        config: source.config.clone(),
    };
    let report = alias.inventory(InventoryLimits::default()).unwrap();
    assert_eq!(report.runtime, source.runtime.canonicalize().unwrap());
    assert_eq!(report.sessions.len(), 3);
    assert!(report.sessions[0].empty);
    assert!(report.sessions[0].cwd_requires_override);
    let reviewed = &report.sessions[1];
    assert_eq!(reviewed.path, Path::new("project/a.jsonl"));
    assert_eq!(reviewed.aliases, [Path::new("project/alias.jsonl")]);
    assert_eq!(reviewed.original_session_id, "source-id");
    assert_eq!(reviewed.bytes, original.len());
    assert_eq!(reviewed.entries, 1);
    assert_eq!(reviewed.format_version, 3);
    assert!(!reviewed.cwd_requires_override);
    let divergent = &report.sessions[2];
    assert_eq!(reviewed.source_identity, divergent.source_identity);
    assert_ne!(reviewed.sha256, divergent.sha256);
    assert_eq!(report.conflicting_sessions.len(), 1);
    assert_eq!(
        report.conflicting_sessions[0].paths,
        [Path::new("project/a.jsonl"), Path::new("project/b.jsonl")]
    );

    let captured = source
        .capture_session(reviewed, LegacyImportLimits::default())
        .unwrap();
    assert_eq!(
        captured.provenance().source_identity,
        reviewed.source_identity
    );
    assert_eq!(captured.original_text(), original);
    let json = serde_json::to_string(&report).unwrap();
    assert!(!json.contains(TRANSCRIPT));
    assert!(!json.contains("divergent revision"));

    let mut non_utf8 = reviewed.clone();
    non_utf8.path = OsString::from_vec(b"project/\xff.jsonl".to_vec()).into();
    let encoded = serde_json::to_value(non_utf8).unwrap();
    assert_eq!(
        encoded["path"],
        json!({"unix_path_hex":"70726f6a6563742fff2e6a736f6e6c"})
    );
}

#[test]
fn recapture_rejects_mutation_and_paths_outside_the_session_tree() {
    let temp = tempfile::tempdir().unwrap();
    let source = source(temp.path());
    let path = source
        .runtime
        .join(AGENT_DIR)
        .join("sessions/project/session.jsonl");
    fs::write(&path, transcript("same", temp.path(), "old")).unwrap();
    let inventory = source.inventory(InventoryLimits::default()).unwrap();
    let reviewed = &inventory.sessions[0];
    fs::write(&path, transcript("same", temp.path(), "new")).unwrap();
    assert!(matches!(
        source.capture_session(reviewed, LegacyImportLimits::default()),
        Err(InventoryError::Source {
            problem: SourceProblem::Changed,
            ..
        })
    ));
    let mut invalid = reviewed.clone();
    invalid.path = "../session.jsonl".into();
    assert!(matches!(
        source.capture_session(&invalid, LegacyImportLimits::default()),
        Err(InventoryError::InvalidSessionPath(_))
    ));
    fs::remove_file(&path).unwrap();
    let outside = temp.path().join("outside.jsonl");
    fs::write(&outside, transcript("same", temp.path(), "old")).unwrap();
    symlink(&outside, &path).unwrap();
    assert!(matches!(
        source.capture_session(reviewed, LegacyImportLimits::default()),
        Err(InventoryError::Source {
            problem: SourceProblem::NotRegular,
            ..
        })
    ));
}

#[test]
fn inventory_ignores_external_trees_and_masks_parser_and_settings_contents() {
    let temp = tempfile::tempdir().unwrap();
    let source = source(temp.path());
    let sessions = source.runtime.join(AGENT_DIR).join("sessions");
    let outside = temp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(
        outside.join("remote.jsonl"),
        transcript("remote", temp.path(), TRANSCRIPT),
    )
    .unwrap();
    symlink(&outside, sessions.join("linked project")).unwrap();
    symlink(
        outside.join("remote.jsonl"),
        sessions.join("project/symlink.jsonl"),
    )
    .unwrap();
    fs::create_dir_all(sessions.join("project/deeper")).unwrap();
    fs::write(
        sessions.join("project/deeper/remote.jsonl"),
        transcript("deep", temp.path(), TRANSCRIPT),
    )
    .unwrap();
    fs::write(sessions.join("project/bad.jsonl"), b"{PRIVATE JSON").unwrap();
    fs::write(sessions.join("project/bytes.jsonl"), b"\xff").unwrap();
    fs::write(
        sessions.join("project/unknown.jsonl"),
        format!(
            "{}{}\n",
            header("unknown", temp.path()),
            json!({
                "type": PRIVATE_ENTRY_TYPE, "id": "test-entry", "parentId": null,
                "timestamp": "2026-03-06T12:00:00Z"
            })
        ),
    )
    .unwrap();
    fs::write(source.config.join("settings.toml"), PRIVATE_SETTINGS).unwrap();
    fs::write(
        source.runtime.join(AGENT_DIR).join("settings.json"),
        PRIVATE_SETTINGS,
    )
    .unwrap();
    let model = &MODEL_CATALOG[0];
    let model_path = source
        .runtime
        .join("models")
        .join(model.mac_artifact.directory.unwrap());
    fs::create_dir_all(model_path.parent().unwrap()).unwrap();
    symlink(&outside, &model_path).unwrap();

    let report = source.inventory(InventoryLimits::default()).unwrap();
    assert_eq!(report.sessions.len(), 1);
    assert_eq!(
        report.sessions[0]
            .issue_counts
            .get(&IssueKind::UnknownEntry),
        Some(&1)
    );
    let rejected: Vec<_> = report
        .rejected_sessions
        .iter()
        .map(|entry| entry.problem)
        .collect();
    assert_eq!(
        rejected,
        [
            SourceProblem::InvalidSession { line: Some(1) },
            SourceProblem::InvalidUtf8,
            SourceProblem::NotRegular,
        ]
    );
    assert_eq!(report.settings.len(), 2);
    assert!(matches!(report.settings[0].kind, SettingsSourceKind::Agent));
    assert!(matches!(
        report.settings[1].kind,
        SettingsSourceKind::Launcher
    ));
    assert_eq!(
        report.settings[0].snapshot.as_ref().unwrap().bytes,
        PRIVATE_SETTINGS.len()
    );
    assert_eq!(report.models.len(), 1);
    assert_eq!(report.models[0].id, model.id);
    assert_eq!(
        report.models[0].canonical_directory,
        outside.canonicalize().unwrap()
    );

    let json = serde_json::to_string(&report).unwrap();
    for private_value in [
        TRANSCRIPT,
        PRIVATE_SETTINGS,
        PRIVATE_ENTRY_TYPE,
        "PRIVATE JSON",
    ] {
        assert!(
            !json.contains(private_value),
            "inventory leaked {private_value}"
        );
    }

    // The report names the earlier install's directories by label, and never
    // shows where they are.
    let shown: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(shown["runtime"], "earlier install runtime");
    assert_eq!(
        shown["settings"][0]["path"],
        "earlier install/settings.json"
    );
    assert_eq!(
        shown["settings"][1]["path"],
        "earlier install configuration/settings.toml"
    );
    assert_eq!(
        shown["models"],
        json!([{
            "id": model.id,
            "directory": format!(
                "earlier install runtime/models/{}",
                model.mac_artifact.directory.unwrap()
            ),
        }])
    );
    for location in [temp.path().to_owned(), temp.path().canonicalize().unwrap()] {
        assert!(!json.contains(location.to_str().unwrap()), "{json}");
    }
}

/// Errors name a directory of the earlier install by its label, whether the
/// source gives it as located or through a link.
#[test]
fn inventory_errors_name_the_earlier_install_by_label() {
    let temp = tempfile::tempdir().unwrap();
    let source = source(temp.path());
    let sessions = source.runtime.join(AGENT_DIR).join("sessions");
    for name in ["a.jsonl", "b.jsonl", "c.jsonl"] {
        fs::write(sessions.join(name), "x").unwrap();
    }
    let alias = temp.path().join("previous-runtime");
    symlink(&source.runtime, &alias).unwrap();
    let limits = InventoryLimits {
        max_directory_entries: 3,
        ..InventoryLimits::default()
    };
    for runtime in [source.runtime.clone(), alias] {
        let source = LegacySource {
            runtime,
            config: source.config.clone(),
        };
        let error = source.inventory(limits).unwrap_err();
        assert!(matches!(error, InventoryError::Io { .. }), "{error:?}");
        assert_eq!(
            error.to_string(),
            "could not access migration source \"earlier install/sessions\": \
             migration directory entry limit exceeded"
        );
    }

    fs::write(source.config.join("settings.toml"), "lightpanda = false").unwrap();
    let reviewed = source.inventory(InventoryLimits::default()).unwrap();
    fs::write(source.config.join("settings.toml"), "lightpanda = true").unwrap();
    let error = source.review_preferences(reviewed).err().unwrap();
    assert_eq!(
        error.to_string(),
        "could not capture migration source \"earlier install configuration/settings.toml\": \
         source file changed or disappeared"
    );
    assert_eq!(
        source.shown_path(&source.config.canonicalize().unwrap().join("a/b")),
        "earlier install configuration/a/b"
    );
    assert_eq!(
        source.shown_path(&source.runtime.join("models")),
        "earlier install runtime/models"
    );
    assert_eq!(
        source.shown_path(Path::new("project/a.jsonl")),
        "project/a.jsonl"
    );
}

#[test]
fn budgets_cover_rejected_sources_and_non_session_directory_entries() {
    let temp = tempfile::tempdir().unwrap();
    let source = source(temp.path());
    let sessions = source.runtime.join(AGENT_DIR).join("sessions");
    let session = header("session", temp.path());
    fs::write(sessions.join("a.jsonl"), b"bad").unwrap();
    fs::write(sessions.join("b.jsonl"), &session).unwrap();
    fs::write(sessions.join("noise.txt"), "text").unwrap();

    let limits = InventoryLimits {
        max_total_bytes: session.len(),
        ..InventoryLimits::default()
    };
    assert!(matches!(
        source.inventory(limits),
        Err(InventoryError::Source {
            problem: SourceProblem::TotalByteLimit,
            ..
        })
    ));
    let limits = InventoryLimits {
        max_directory_entries: 3,
        ..InventoryLimits::default()
    };
    assert!(matches!(
        source.inventory(limits),
        Err(InventoryError::Io { .. })
    ));
    let limits = InventoryLimits {
        session: LegacyImportLimits {
            max_source_bytes: session.len() - 1,
            ..LegacyImportLimits::default()
        },
        ..InventoryLimits::default()
    };
    let report = source.inventory(limits).unwrap();
    assert!(report.sessions.is_empty());
    assert_eq!(
        report.rejected_sessions[1].problem,
        SourceProblem::ByteLimit
    );
}
