#![cfg(feature = "server")]

use quip_runtime::{
    RuntimePaths,
    migration::{
        InventoryError, InventoryLimits, QwenPiSource, SettingsImportError, SourceProblem,
    },
    settings::{MAX_SYSTEM_PROMPT_BYTES, ManagedOmlxSettings, Settings},
};
use std::{fs, os::unix::fs::symlink, path::Path};

fn source(root: &Path, settings: &[u8]) -> QwenPiSource {
    let source = QwenPiSource {
        runtime: root.join("old runtime"),
        config: root.join("old config"),
    };
    fs::create_dir_all(&source.config).unwrap();
    fs::write(source.config.join("settings.toml"), settings).unwrap();
    source
}

#[test]
fn reviewed_preferences_overlay_supported_fields_and_preserve_source_and_quip_overrides() {
    let root = tempfile::tempdir().unwrap();
    let document = br#"
        model = "qwen4-standard"
        instances = 2
        idle_timeout_seconds = 0
        lightpanda = false
        system_prompt = "private prompt"
        future_setting = "private setting"

        [skills]
        codex = false
        claude = true
        additional_dirs = ["~", "/different skills"]
        future_skill = "private skill"
    "#;
    let source = source(root.path(), document);
    fs::create_dir_all(source.runtime.join("pi")).unwrap();
    let pi = br#"{"externalEditor":"private editor","theme":"private theme","extensions":["private command"],"defaultProjectTrust":"always"}"#;
    fs::write(source.runtime.join("pi/settings.json"), pi).unwrap();
    let inventory = source.inventory(InventoryLimits::default()).unwrap();
    let preferences = source.review_preferences(inventory).unwrap();
    assert_eq!(preferences.model(), Some("qwen4-standard"));
    let mut quip = Settings::default();
    quip.skills.claude_plugins = false;
    quip.model_storage.directory = Some("/my Quip models".into());
    quip.model_storage
        .locations
        .insert("qwen4-standard".into(), "/selected weights".into());
    preferences.apply_global(&mut quip).unwrap();
    assert_eq!(quip.system_prompt, "private prompt");
    assert_eq!(quip.external_editor.as_deref(), Some("private editor"));
    assert!(!quip.lightpanda);
    assert!(!quip.skills.codex);
    assert!(quip.skills.claude);
    assert!(!quip.skills.claude_plugins);
    assert_eq!(quip.skills.additional_dirs[0].as_os_str(), "~/");
    assert_eq!(
        quip.skills.additional_dirs[1],
        Path::new("/different skills")
    );
    assert_eq!(
        quip.model_storage.directory.as_deref(),
        Some(Path::new("/my Quip models"))
    );
    assert_eq!(
        quip.model_storage.locations["qwen4-standard"],
        Path::new("/selected weights")
    );
    let mut engine = ManagedOmlxSettings::new("/python".into());
    preferences.apply_engine(&mut engine);
    assert_eq!(engine.instances.get(), 2);
    assert_eq!(engine.idle_timeout_seconds, 0);
    let report = serde_json::to_string(&preferences.review).unwrap();
    assert!(report.contains("qwen_pi.future_setting"));
    assert!(report.contains("qwen_pi.skills.future_skill"));
    assert!(report.contains("pi.theme"));
    assert!(report.contains("pi.extensions"));
    // The imported project trust fallback is reported, never applied:
    // Quip's decisions pin reviewed resources, which folder booleans cannot.
    assert!(report.contains(".defaultProjectTrust"));
    assert_eq!(
        quip.default_project_trust,
        quip_types::DefaultProjectTrust::Ask
    );
    assert!(!report.contains("private "));
    assert_eq!(
        fs::read(source.config.join("settings.toml")).unwrap(),
        document
    );
    assert_eq!(
        fs::read(source.runtime.join("pi/settings.json")).unwrap(),
        pi
    );
}

#[test]
fn legacy_settings_snapshots_reject_changes_and_non_utf8_without_echoing_values() {
    let root = tempfile::tempdir().unwrap();
    let source = source(root.path(), b"lightpanda = false");
    let reviewed = source.inventory(InventoryLimits::default()).unwrap();
    let document = source.config.join("settings.toml");
    fs::write(&document, "lightpanda = true").unwrap();
    assert!(matches!(
        source.review_preferences(reviewed),
        Err(SettingsImportError::Inventory(InventoryError::Source {
            problem: SourceProblem::Changed,
            ..
        }))
    ));
    fs::write(&document, b"not UTF-8\xff").unwrap();
    let reviewed = source.inventory(InventoryLimits::default()).unwrap();
    assert!(matches!(
        source.review_preferences(reviewed),
        Err(SettingsImportError::Inventory(InventoryError::Source {
            problem: SourceProblem::InvalidUtf8,
            ..
        }))
    ));
    let original = format!(
        "system_prompt = \"private {}\"",
        "x".repeat(MAX_SYSTEM_PROMPT_BYTES)
    );
    fs::write(&document, &original).unwrap();
    let reviewed = source.inventory(InventoryLimits::default()).unwrap();
    assert!(matches!(
        source.review_preferences(reviewed),
        Err(SettingsImportError::Settings(_))
    ));
    assert_eq!(fs::read_to_string(document).unwrap(), original);
}

#[test]
fn migration_keeps_destination_writes_out_of_the_source_tree_and_aliased_weights() {
    let root = tempfile::tempdir().unwrap();
    let source = source(root.path(), b"model = \"qwen4-standard\"");
    let original_model = root.path().join("shared weights");
    fs::create_dir_all(&original_model).unwrap();
    let models = source.runtime.join("models");
    fs::create_dir_all(&models).unwrap();
    symlink(&original_model, models.join("Qwen4-35B-A3B-oQ8e-mtp")).unwrap();
    let alias = root.path().join("config alias");
    symlink(&source.config, &alias).unwrap();
    let reviewed = source.inventory(InventoryLimits::default()).unwrap();
    let preferences = source.review_preferences(reviewed).unwrap();
    let state = root.path().join("fresh state");
    for unsafe_path in [
        alias.join("data"),
        original_model.join("data"),
        source.runtime.clone(),
    ] {
        let paths = RuntimePaths::new(&state, unsafe_path).unwrap();
        assert!(matches!(
            preferences.destination(&paths),
            Err(SettingsImportError::OverlappingSource)
        ));
    }
    assert!(matches!(
        preferences.protect_source_model(&original_model),
        Err(SettingsImportError::SourceModelDestination)
    ));
    let paths = RuntimePaths::new(&state, root.path().join("new config")).unwrap();
    preferences.destination(&paths).unwrap();
    assert!(!state.exists());
    assert!(!paths.config.exists());
}
