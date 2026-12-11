#![cfg(feature = "server")]

use quip_runtime::{
    RuntimePaths, SettingsStore,
    migration::{
        InventoryError, InventoryLimits, LegacyPreferences, LegacySource, SettingsImportError,
        SettingsSourceKind, SourceProblem,
    },
    settings::{MAX_SYSTEM_PROMPT_BYTES, ManagedOmlxSettings, Settings},
};
use quip_types::{
    ContextPreferences, DoubleEscapeAction, ImagePreferences, QuietStartup, ThinkingLevel,
    TreeFilterMode, TuiMode, UiPreferences,
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, os::unix::fs::symlink, path::Path};

/// qwen-pi's bundled Pi `settings.json` (`pi/settings.json` in qwen-pi),
/// which a stock installation copies into its runtime unchanged.
const LEGACY_BUNDLED: &str = r#"{
  "$schema": "https://pi.dev/schemas/settings.schema.json",
  "defaultProvider": "omlx",
  "defaultModel": "local-qwen4",
  "defaultThinkingLevel": "high",
  "enabledModels": ["omlx/local-qwen4"],
  "defaultTools": ["read", "bash", "edit", "write", "grep", "find", "ls"],
  "compaction": {
    "enabled": true,
    "reserveTokens": 65536,
    "keepRecentTokens": 16384
  },
  "branchSummary": { "reserveTokens": 65536 },
  "httpIdleTimeoutMs": 1800000,
  "retry": {
    "enabled": true,
    "maxRetries": 2,
    "baseDelayMs": 2000,
    "maxAgentDelayMs": 10000,
    "provider": { "maxRetries": 0 }
  },
  "cacheWarming": "off",
  "enableAnalytics": false,
  "extensions": ["./extensions/local-context.ts", "./extensions/global-settings.ts"]
}"#;

fn source(root: &Path, settings: &[u8]) -> LegacySource {
    let source = LegacySource {
        runtime: root.join("old runtime"),
        config: root.join("old config"),
    };
    fs::create_dir_all(&source.config).unwrap();
    fs::write(source.config.join("settings.toml"), settings).unwrap();
    source
}

/// Review a qwen-pi installation whose only settings file is Pi's
/// `settings.json`, holding `pi`.
fn review_agent(root: &Path, pi: &str) -> Result<LegacyPreferences, SettingsImportError> {
    let source = LegacySource {
        runtime: root.join("pi runtime"),
        config: root.join("pi config"),
    };
    fs::create_dir_all(source.runtime.join("pi")).unwrap();
    fs::write(source.runtime.join("pi/settings.json"), pi).unwrap();
    let inventory = source.inventory(InventoryLimits::default()).unwrap();
    source.review_preferences(inventory)
}

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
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
    assert!(report.contains("legacy.future_setting"));
    assert!(report.contains("legacy.skills.future_skill"));
    assert!(report.contains("pi.theme"));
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

#[test]
fn pi_preferences_map_onto_quip_settings_by_the_import_table() {
    let root = tempfile::tempdir().unwrap();
    let pi = json!({
        "externalEditor": "private editor",
        "defaultThinkingLevel": "max",
        "modelThinkingLevels": {
            "omlx/qwen4-standard": "low",
            "openrouter/qwen4-abliterated": "minimal",
        },
        "compaction": { "enabled": false, "reserveTokens": 32768, "keepRecentTokens": 8192.0 },
        "hideThinkingBlock": true,
        "quietStartup": "header",
        "doubleEscapeAction": "fork",
        "treeFilterMode": "labeled-only",
        "editorPaddingX": 3,
        "autocompleteMaxVisible": 20,
        "tuiMode": "regular",
        "images": { "autoResize": false, "blockImages": true },
        "theme": "private theme",
    });
    let preferences = review_agent(root.path(), &pi.to_string()).unwrap();
    assert_eq!(
        preferences.review.mapped_fields,
        names(&[
            "pi.autocompleteMaxVisible",
            "pi.compaction.enabled",
            "pi.compaction.keepRecentTokens",
            "pi.compaction.reserveTokens",
            "pi.defaultThinkingLevel",
            "pi.doubleEscapeAction",
            "pi.editorPaddingX",
            "pi.externalEditor",
            "pi.hideThinkingBlock",
            "pi.images.autoResize",
            "pi.images.blockImages",
            "pi.modelThinkingLevels.omlx/qwen4-standard",
            "pi.modelThinkingLevels.openrouter/qwen4-abliterated",
            "pi.quietStartup",
            "pi.treeFilterMode",
            "pi.tuiMode",
        ])
    );
    assert_eq!(preferences.review.unmapped_fields, names(&["pi.theme"]));
    let report = serde_json::to_string(&preferences.review).unwrap();
    assert!(!report.contains("private "));

    let mut quip = Settings::default();
    quip.appearance.hide_thinking = false;
    quip.thinking
        .models
        .insert("qwen4-standard".into(), "xhigh".into());
    quip.thinking
        .models
        .insert("remote-model".into(), "high".into());
    preferences.apply_global(&mut quip).unwrap();
    assert_eq!(quip.external_editor.as_deref(), Some("private editor"));
    assert_eq!(quip.thinking.default, Some(ThinkingLevel::Max));
    // Pi's level for a model replaces Quip's; Quip's other models keep theirs.
    assert_eq!(
        quip.thinking.models,
        BTreeMap::from(
            [
                ("qwen4-abliterated", "minimal"),
                ("qwen4-standard", "low"),
                ("remote-model", "high"),
            ]
            .map(|(model, level)| (model.to_owned(), level.to_owned()))
        )
    );
    assert_eq!(
        quip.context,
        ContextPreferences {
            auto_compaction: false,
            reserve_tokens: Some(32_768),
            keep_recent_tokens: Some(8_192),
        }
    );
    assert!(quip.appearance.hide_thinking);
    assert_eq!(
        quip.ui,
        UiPreferences {
            tui_mode: TuiMode::Regular,
            double_escape_action: DoubleEscapeAction::Fork,
            tree_filter_mode: TreeFilterMode::LabeledOnly,
            quiet_startup: QuietStartup::Header,
            editor_padding_x: 3,
            autocomplete_max_visible: 20,
        }
    );
    assert_eq!(
        quip.images,
        ImagePreferences {
            auto_resize: false,
            block_images: true,
        }
    );

    // Pi's other values for the same keys, including its defaults, replace
    // Quip's as well.
    let pi = json!({
        "compaction": { "enabled": true },
        "hideThinkingBlock": false,
        "quietStartup": true,
        "doubleEscapeAction": "none",
        "treeFilterMode": "no-tools",
        "editorPaddingX": 0,
        "autocompleteMaxVisible": 3,
        "tuiMode": "fullscreen",
        "images": { "autoResize": true, "blockImages": false },
    });
    let root = tempfile::tempdir().unwrap();
    review_agent(root.path(), &pi.to_string())
        .unwrap()
        .apply_global(&mut quip)
        .unwrap();
    assert!(quip.context.auto_compaction);
    assert!(!quip.appearance.hide_thinking);
    assert_eq!(quip.ui.quiet_startup, QuietStartup::On);
    assert_eq!(quip.ui.double_escape_action, DoubleEscapeAction::None);
    assert_eq!(quip.ui.tree_filter_mode, TreeFilterMode::NoTools);
    assert_eq!(quip.ui.editor_padding_x, 0);
    assert_eq!(quip.ui.autocomplete_max_visible, 3);
    assert_eq!(quip.ui.tui_mode, TuiMode::Fullscreen);
    assert_eq!(quip.images, ImagePreferences::default());
}

#[test]
fn qwen_pi_bundled_compaction_budgets_keep_quip_automatic() {
    let root = tempfile::tempdir().unwrap();
    let preferences = review_agent(root.path(), LEGACY_BUNDLED).unwrap();
    // The review lists the bundled budgets as unmapped, since nothing is
    // written for them.
    assert_eq!(
        preferences.review.mapped_fields,
        names(&["pi.compaction.enabled", "pi.defaultThinkingLevel"])
    );
    assert_eq!(
        preferences.review.unmapped_fields,
        names(&[
            "pi.$schema",
            "pi.branchSummary",
            "pi.cacheWarming",
            "pi.compaction.keepRecentTokens (qwen-pi default)",
            "pi.compaction.reserveTokens (qwen-pi default)",
            "pi.defaultModel",
            "pi.defaultProvider",
            "pi.defaultTools",
            "pi.enableAnalytics",
            "pi.enabledModels",
            "pi.extensions",
            "pi.httpIdleTimeoutMs",
            "pi.retry",
        ])
    );
    let mut quip = Settings::default();
    preferences.apply_global(&mut quip).unwrap();
    assert_eq!(quip.context, ContextPreferences::default());
    assert_eq!(quip.thinking.default, Some(ThinkingLevel::High));
    let document = quip.to_toml().unwrap();
    assert!(!document.contains("[context]"), "{document}");
    assert!(
        document.contains("[thinking]\ndefault = \"high\""),
        "{document}"
    );

    // The bundled values leave a budget Quip already has alone, and other
    // values become overrides.
    let mut quip = Settings::default();
    quip.context.reserve_tokens = Some(8_192);
    quip.context.keep_recent_tokens = Some(4_096);
    preferences.apply_global(&mut quip).unwrap();
    assert_eq!(quip.context.reserve_tokens, Some(8_192));
    assert_eq!(quip.context.keep_recent_tokens, Some(4_096));
    let mut changed: Value = serde_json::from_str(LEGACY_BUNDLED).unwrap();
    changed["compaction"]["reserveTokens"] = json!(32_768);
    let root = tempfile::tempdir().unwrap();
    let preferences = review_agent(root.path(), &changed.to_string()).unwrap();
    assert!(
        preferences
            .review
            .mapped_fields
            .contains(&"pi.compaction.reserveTokens".to_owned())
    );
    preferences.apply_global(&mut quip).unwrap();
    assert_eq!(quip.context.reserve_tokens, Some(32_768));
    assert_eq!(quip.context.keep_recent_tokens, Some(4_096));

    // JavaScript reads 65536.0 as 65536, so it is the bundled value too.
    let pi = json!({ "compaction": { "reserveTokens": 65_536.0, "keepRecentTokens": 16_384 } });
    let root = tempfile::tempdir().unwrap();
    let preferences = review_agent(root.path(), &pi.to_string()).unwrap();
    assert!(preferences.review.mapped_fields.is_empty());
    assert_eq!(
        preferences.review.unmapped_fields,
        names(&[
            "pi.compaction.keepRecentTokens (qwen-pi default)",
            "pi.compaction.reserveTokens (qwen-pi default)",
        ])
    );
    let mut quip = Settings::default();
    preferences.apply_global(&mut quip).unwrap();
    assert_eq!(quip.context, ContextPreferences::default());
}

#[test]
fn pi_values_quip_cannot_take_are_reported_with_the_reason_and_never_clamped() {
    let root = tempfile::tempdir().unwrap();
    let pi = json!({
        "defaultThinkingLevel": "extreme",
        "modelThinkingLevels": {
            "omlx/local-qwen4": "high",
            "qwen4-standard": "high",
            "omlx/qwen4-standard": "low",
            "llama/qwen4-standard": "high",
            "omlx/qwen4-abliterated": "turbo",
            "omlx/a model with spaces": "high",
        },
        "compaction": {
            "reserveTokens": 0,
            "keepRecentTokens": 16_777_217,
            "modelOverrides": { "omlx/local-qwen4": { "reserveTokens": 1 } },
        },
        "quietStartup": "loud",
        "doubleEscapeAction": "both",
        "treeFilterMode": "tools",
        "editorPaddingX": 4,
        "autocompleteMaxVisible": 21,
        "tuiMode": "Fullscreen",
        "images": { "maxWidth": 2000 },
    });
    let preferences = review_agent(root.path(), &pi.to_string()).unwrap();
    assert_eq!(
        preferences.review.mapped_fields,
        names(&["pi.modelThinkingLevels.omlx/qwen4-standard"])
    );
    assert_eq!(
        preferences.review.unmapped_fields,
        names(&[
            "pi.autocompleteMaxVisible (out of range)",
            "pi.compaction.keepRecentTokens (out of range)",
            "pi.compaction.modelOverrides",
            "pi.compaction.reserveTokens (out of range)",
            "pi.defaultThinkingLevel (out of range)",
            "pi.doubleEscapeAction (out of range)",
            "pi.editorPaddingX (out of range)",
            "pi.images.maxWidth",
            "pi.modelThinkingLevels.<model> (not a Quip model)",
            "pi.modelThinkingLevels.llama/qwen4-standard (conflicting level)",
            "pi.modelThinkingLevels.omlx/local-qwen4 (not a Quip model)",
            "pi.modelThinkingLevels.omlx/qwen4-abliterated (out of range)",
            "pi.quietStartup (out of range)",
            "pi.treeFilterMode (out of range)",
            "pi.tuiMode (out of range)",
        ])
    );
    let mut quip = Settings::default();
    quip.context.reserve_tokens = Some(8_192);
    quip.ui.editor_padding_x = 1;
    quip.ui.autocomplete_max_visible = 7;
    let mut expected = quip.clone();
    expected
        .thinking
        .models
        .insert("qwen4-standard".into(), "low".into());
    preferences.apply_global(&mut quip).unwrap();
    assert_eq!(quip.to_toml().unwrap(), expected.to_toml().unwrap());

    for (pi, unmapped) in [
        (json!({ "editorPaddingX": -1 }), "pi.editorPaddingX"),
        (json!({ "editorPaddingX": 1.5 }), "pi.editorPaddingX"),
        (
            json!({ "autocompleteMaxVisible": 2 }),
            "pi.autocompleteMaxVisible",
        ),
        (
            json!({ "autocompleteMaxVisible": 300 }),
            "pi.autocompleteMaxVisible",
        ),
        (
            json!({ "compaction": { "reserveTokens": 16_777_217 } }),
            "pi.compaction.reserveTokens",
        ),
        (
            json!({ "compaction": { "keepRecentTokens": 0 } }),
            "pi.compaction.keepRecentTokens",
        ),
        (
            json!({ "compaction": { "keepRecentTokens": -16_384 } }),
            "pi.compaction.keepRecentTokens",
        ),
        (
            json!({ "compaction": { "reserveTokens": 65_536.5 } }),
            "pi.compaction.reserveTokens",
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let preferences = review_agent(root.path(), &pi.to_string()).unwrap();
        assert!(preferences.review.mapped_fields.is_empty(), "{pi}");
        assert_eq!(
            preferences.review.unmapped_fields,
            [format!("{unmapped} (out of range)")],
            "{pi}"
        );
        let mut quip = Settings::default();
        preferences.apply_global(&mut quip).unwrap();
        assert_eq!(
            quip.to_toml().unwrap(),
            Settings::default().to_toml().unwrap(),
            "{pi}"
        );
    }
}

#[test]
fn the_review_names_only_quip_models_among_pi_per_model_levels() {
    let root = tempfile::tempdir().unwrap();
    let pi = json!({
        "modelThinkingLevels": {
            "https://alice:hunter2@proxy.example.com/qwen4-standard": "low",
            "corp.internal-host.example:8443/secret-project-model": "high",
            "private-provider/private-model": "high",
            "omlx/local-qwen4-private": "high",
            "alice:hunter2@proxy.example.com/qwen4-abliterated": "medium",
            "omlx/local-qwen4": "high",
            "omlx/local-qwen4-2": "low",
        },
    });
    let preferences = review_agent(root.path(), &pi.to_string()).unwrap();
    // A catalog model keeps its name behind a provider that is not a plain
    // name.
    assert_eq!(
        preferences.review.mapped_fields,
        names(&["pi.modelThinkingLevels.<provider>/qwen4-abliterated"])
    );
    // qwen-pi's own aliases for Quip's model are public; other models are
    // not named.
    assert_eq!(
        preferences.review.unmapped_fields,
        names(&[
            "pi.modelThinkingLevels.<model> (not a Quip model)",
            "pi.modelThinkingLevels.omlx/local-qwen4 (not a Quip model)",
            "pi.modelThinkingLevels.omlx/local-qwen4-2 (not a Quip model)",
        ])
    );
    let report = serde_json::to_string(&preferences.review).unwrap();
    for private in [
        "alice",
        "hunter2",
        "proxy.example",
        "internal-host",
        "secret-project",
        "private-provider",
        "private-model",
        "qwen4-private",
    ] {
        assert!(!report.contains(private), "{private}: {report}");
    }
    let mut quip = Settings::default();
    preferences.apply_global(&mut quip).unwrap();
    assert_eq!(
        quip.thinking.models,
        BTreeMap::from([("qwen4-abliterated".to_owned(), "medium".to_owned())])
    );
}

#[test]
fn dotted_pi_keys_reach_no_row_inside_an_object_as_pi_never_reads_them() {
    // Pi reads `settings.compaction?.enabled`, never a top-level
    // "compaction.enabled", and no key named "*".
    let root = tempfile::tempdir().unwrap();
    let pi = json!({
        "compaction.enabled": false,
        "images.blockImages": true,
        "modelThinkingLevels.*": "high",
        "modelThinkingLevels.omlx/qwen4-standard": "low",
        "compaction": { "images.blockImages": true },
        "modelThinkingLevels": { "*": "low" },
    });
    let preferences = review_agent(root.path(), &pi.to_string()).unwrap();
    assert!(preferences.review.mapped_fields.is_empty());
    assert_eq!(
        preferences.review.unmapped_fields,
        names(&[
            "pi.<nonstandard field name>",
            "pi.compaction.<nonstandard field name>",
            "pi.modelThinkingLevels.<model> (not a Quip model)",
        ])
    );
    let mut quip = Settings::default();
    preferences.apply_global(&mut quip).unwrap();
    assert_eq!(
        quip.to_toml().unwrap(),
        Settings::default().to_toml().unwrap()
    );
}

#[test]
fn pi_values_of_the_wrong_type_stop_the_import_and_null_values_are_unset() {
    for (pi, name) in [
        (json!({ "externalEditor": ["vim"] }), "pi.externalEditor"),
        (
            json!({ "defaultThinkingLevel": 4 }),
            "pi.defaultThinkingLevel",
        ),
        (
            json!({ "modelThinkingLevels": ["omlx/qwen4-standard"] }),
            "pi.modelThinkingLevels",
        ),
        (
            json!({ "modelThinkingLevels": { "omlx/local-qwen4": 3 } }),
            "pi.modelThinkingLevels.omlx/local-qwen4",
        ),
        (
            json!({ "modelThinkingLevels": { "corp/secret-model": 3 } }),
            "pi.modelThinkingLevels.<model>",
        ),
        (json!({ "compaction": true }), "pi.compaction"),
        (
            json!({ "compaction": { "enabled": "yes" } }),
            "pi.compaction.enabled",
        ),
        (
            json!({ "compaction": { "reserveTokens": "65536" } }),
            "pi.compaction.reserveTokens",
        ),
        (
            json!({ "hideThinkingBlock": "true" }),
            "pi.hideThinkingBlock",
        ),
        (json!({ "quietStartup": 1 }), "pi.quietStartup"),
        (json!({ "quietStartup": 0 }), "pi.quietStartup"),
        (
            json!({ "doubleEscapeAction": false }),
            "pi.doubleEscapeAction",
        ),
        (
            json!({ "treeFilterMode": ["default"] }),
            "pi.treeFilterMode",
        ),
        (json!({ "editorPaddingX": "2" }), "pi.editorPaddingX"),
        (
            json!({ "autocompleteMaxVisible": true }),
            "pi.autocompleteMaxVisible",
        ),
        (json!({ "tuiMode": false }), "pi.tuiMode"),
        (json!({ "tuiMode": 1 }), "pi.tuiMode"),
        (json!({ "images": "blocked" }), "pi.images"),
        (json!({ "images": [] }), "pi.images"),
        (
            json!({ "images": { "blockImages": 1 } }),
            "pi.images.blockImages",
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        // The other keys of a long file do not hide which one is wrong.
        let mut file = json!({ "theme": "dark", "editorPaddingX": 1, "tuiMode": "regular" });
        file.as_object_mut()
            .unwrap()
            .extend(pi.as_object().unwrap().clone());
        let Err(error) = review_agent(root.path(), &file.to_string()) else {
            panic!("{pi} was accepted");
        };
        assert!(
            matches!(&error, SettingsImportError::WrongJsonType(found) if found == name),
            "{pi}: {error:?}"
        );
        assert_eq!(
            error.to_string(),
            format!("Pi settings.json: {name} has the wrong JSON type"),
        );
    }
    // A file that is not a JSON object is still malformed as a whole.
    for pi in ["{", "[]", "\"settings\""] {
        let root = tempfile::tempdir().unwrap();
        assert!(
            matches!(
                review_agent(root.path(), pi),
                Err(SettingsImportError::InvalidSettings(SettingsSourceKind::Pi))
            ),
            "{pi}"
        );
    }

    let root = tempfile::tempdir().unwrap();
    let pi = json!({
        "editorPaddingX": null,
        "compaction": null,
        "images": { "blockImages": null },
        "modelThinkingLevels": { "omlx/qwen4-standard": null },
    });
    let preferences = review_agent(root.path(), &pi.to_string()).unwrap();
    assert!(preferences.review.mapped_fields.is_empty());
    assert!(preferences.review.unmapped_fields.is_empty());
}

#[test]
fn imported_pi_preferences_change_leaves_of_a_saved_file_and_keep_its_comments() {
    let root = tempfile::tempdir().unwrap();
    let store = SettingsStore::open(root.path().join("quip config")).unwrap();
    let initial = store.initialize(Settings::default()).unwrap();
    let document = "\
# Quip settings kept by hand.
schema_version = 1
revision = 1

[execution]
mode = \"journal_only\" # No model yet.

# Pi's editor padding.
[ui]
editor_padding_x = 1 # One cell.
";
    let saved = store.update_document(&initial.stamp, document).unwrap();
    let pi = json!({
        "editorPaddingX": 2,
        "tuiMode": "regular",
        "compaction": { "enabled": false },
        "modelThinkingLevels": { "omlx/qwen4-standard": "xhigh" },
    });
    let preferences = review_agent(root.path(), &pi.to_string()).unwrap();
    let mut settings = saved.settings.clone();
    preferences.apply_global(&mut settings).unwrap();
    // Setup saves the imported settings through the same merge.
    let updated = store.update(&saved.stamp, settings).unwrap();
    for comment in [
        "# Quip settings kept by hand.",
        "mode = \"journal_only\" # No model yet.",
        "# Pi's editor padding.\n[ui]",
        "editor_padding_x = 2 # One cell.",
    ] {
        assert!(updated.toml.contains(comment), "{}", updated.toml);
    }
    let loaded = store.load().unwrap().settings;
    assert_eq!(loaded.ui.editor_padding_x, 2);
    assert_eq!(loaded.ui.tui_mode, TuiMode::Regular);
    assert!(!loaded.context.auto_compaction);
    assert_eq!(
        loaded
            .thinking
            .models
            .get("qwen4-standard")
            .map(String::as_str),
        Some("xhigh")
    );
}
