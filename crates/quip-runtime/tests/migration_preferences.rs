#![cfg(feature = "server")]

use quip_runtime::{
    RuntimePaths,
    migration::{
        InventoryError, InventoryLimits, QwenPiSource, SettingsImportError, SettingsImportReview,
        SettingsSourceKind, SourceProblem,
    },
    settings::{MAX_SYSTEM_PROMPT_BYTES, ManagedOmlxSettings, Settings},
};
use serde_json::json;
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
    let pi = br#"{"externalEditor":"private editor","theme":"private theme","extensions":["private command"]}"#;
    fs::write(source.runtime.join("pi/settings.json"), pi).unwrap();
    let inventory = source.inventory(InventoryLimits::default()).unwrap();
    let preferences = source.review_preferences(inventory).unwrap();
    assert_eq!(preferences.model(), Some("qwen4-standard"));
    let mut quip = Settings::default();
    quip.skills.claude_plugins = false;
    quip.appearance.theme = Some("my Quip theme".into());
    quip.model_storage.directory = Some("/my Quip models".into());
    quip.model_storage
        .locations
        .insert("qwen4-standard".into(), "/selected weights".into());
    preferences.apply_global(&mut quip).unwrap();
    assert_eq!(quip.system_prompt, "private prompt");
    assert_eq!(quip.external_editor.as_deref(), Some("private editor"));
    // qwen-pi's custom themes live where Quip does not look, so Quip's own
    // theme stays.
    assert_eq!(quip.appearance.theme.as_deref(), Some("my Quip theme"));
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
    let review = &preferences.review;
    assert!(review.mapped_fields.contains(&"pi.externalEditor"));
    assert!(!review.mapped_fields.contains(&"pi.theme"));
    assert!(review.unmapped_fields.contains(&"pi.theme".to_owned()));
    let report = serde_json::to_string(review).unwrap();
    assert!(report.contains("qwen_pi.future_setting"));
    assert!(report.contains("qwen_pi.skills.future_skill"));
    assert!(report.contains("pi.extensions"));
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

/// Review a source whose Pi `settings.json` is `pi`, and lay its preferences
/// over Quip settings that already choose a theme.
fn import_pi(pi: &str) -> Result<(Settings, SettingsImportReview), SettingsImportError> {
    let root = tempfile::tempdir().unwrap();
    let source = source(root.path(), b"");
    fs::create_dir_all(source.runtime.join("pi")).unwrap();
    fs::write(source.runtime.join("pi/settings.json"), pi).unwrap();
    let inventory = source.inventory(InventoryLimits::default()).unwrap();
    let preferences = source.review_preferences(inventory)?;
    let mut quip = Settings::default();
    quip.appearance.theme = Some("my Quip theme".into());
    preferences.apply_global(&mut quip).unwrap();
    Ok((quip, preferences.review))
}

#[test]
fn pi_theme_imports_only_pi_built_in_themes_and_pairs_of_them() {
    let mapped = [
        ("dark", Some("dark")),
        ("light", Some("light")),
        // `system` is Quip's default, which its settings leave out.
        ("system", None),
        ("light/dark", Some("light/dark")),
        ("dark/system", Some("dark/system")),
        // Pi trims each side of a pair as JavaScript does, which takes
        // U+FEFF and U+00A0 as well as spaces and tabs.
        (" light /\tdark ", Some("light/dark")),
        ("\u{feff}light/dark\u{a0}", Some("light/dark")),
    ];
    for (theme, stored) in mapped {
        let pi = json!({ "theme": theme }).to_string();
        let (quip, review) = import_pi(&pi).unwrap();
        assert_eq!(quip.appearance.theme.as_deref(), stored, "{theme}");
        assert_eq!(review.mapped_fields, ["pi.theme"], "{theme}");
        assert!(review.unmapped_fields.is_empty(), "{theme}");
    }
    let unmapped = [
        "private theme",
        "solarized/dark",
        "light/private theme",
        // Pi uses a single name as written, so these name no built-in theme.
        " dark",
        "dark ",
        "Dark",
        "",
        // Pi reads no pair from these, and uses `system` for the last two
        // without a word.
        "light/",
        "/dark",
        "light/dark/system",
        "light//dark",
        // JavaScript's trim keeps U+0085, so Pi looks for a theme named
        // `dark` followed by it.
        "light/dark\u{85}",
    ];
    for theme in unmapped {
        let pi = json!({ "theme": theme }).to_string();
        let (quip, review) = import_pi(&pi).unwrap();
        assert_eq!(
            quip.appearance.theme.as_deref(),
            Some("my Quip theme"),
            "{theme}"
        );
        assert!(review.mapped_fields.is_empty(), "{theme}");
        assert_eq!(review.unmapped_fields, ["pi.theme"], "{theme}");
        let report = serde_json::to_string(&review).unwrap();
        assert!(!report.contains("private theme"), "{theme}");
    }
    // A `null` theme is an unset one, as for `externalEditor`.
    let (quip, review) = import_pi(r#"{"theme":null,"externalEditor":null}"#).unwrap();
    assert_eq!(quip.appearance.theme.as_deref(), Some("my Quip theme"));
    assert!(review.mapped_fields.is_empty());
    assert!(review.unmapped_fields.is_empty());
    // Pi writes its theme as a string, so another type is malformed.
    for theme in ["1", "true", r#"["dark"]"#, r#"{"name":"dark"}"#] {
        let pi = format!(r#"{{"theme":{theme}}}"#);
        assert!(
            matches!(
                import_pi(&pi),
                Err(SettingsImportError::InvalidSettings(SettingsSourceKind::Pi))
            ),
            "{theme}"
        );
    }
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
