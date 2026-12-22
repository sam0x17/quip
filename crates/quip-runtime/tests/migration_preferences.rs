#![cfg(feature = "server")]

use quip_runtime::{
    RuntimePaths, SettingsStore,
    migration::{
        AGENT_DIR, InventoryError, InventoryLimits, LegacyPreferences, LegacySource,
        SettingsImportError, SettingsSourceKind, SourceProblem,
    },
    settings::{MAX_SYSTEM_PROMPT_BYTES, ManagedOmlxSettings, RetrySettings, Settings},
};
use quip_types::{
    ContextPreferences, DoubleEscapeAction, ImagePreferences, QuietStartup, TerminalPreferences,
    ThinkingLevel, TreeFilterMode, TuiMode, UiPreferences,
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, os::unix::fs::symlink, path::Path};

/// The earlier install's bundled agent `settings.json` (in its runtime's
/// [`AGENT_DIR`]),
/// which a stock installation copies into its runtime unchanged.
const LEGACY_BUNDLED: &str = r#"{
  "$schema": "https://example.com/settings.schema.json",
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

/// Review an earlier installation whose only settings file is the agent's
/// `settings.json`, holding `agent`.
fn review_agent(root: &Path, agent: &str) -> Result<LegacyPreferences, SettingsImportError> {
    let source = LegacySource {
        runtime: root.join("previous runtime"),
        config: root.join("previous config"),
    };
    fs::create_dir_all(source.runtime.join(AGENT_DIR)).unwrap();
    fs::write(source.runtime.join(AGENT_DIR).join("settings.json"), agent).unwrap();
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
    fs::create_dir_all(source.runtime.join(AGENT_DIR)).unwrap();
    let agent = br#"{"externalEditor":"private editor","theme":"private theme","extensions":["private command"],"defaultProjectTrust":"always"}"#;
    fs::write(source.runtime.join(AGENT_DIR).join("settings.json"), agent).unwrap();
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
    assert_eq!(engine.instances, std::num::NonZeroU32::new(2));
    assert_eq!(engine.idle_timeout_seconds, 0);
    let report = serde_json::to_string(&preferences.review).unwrap();
    assert!(report.contains("launcher.future_setting"));
    assert!(report.contains("launcher.skills.future_skill"));
    assert!(report.contains("agent.theme"));
    assert!(report.contains("agent.extensions"));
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
        fs::read(source.runtime.join(AGENT_DIR).join("settings.json")).unwrap(),
        agent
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
    let Err(refused) = source.review_preferences(reviewed) else {
        panic!("an oversized prompt must stop the review");
    };
    assert!(
        matches!(refused, SettingsImportError::Settings(_)),
        "{refused}"
    );
    assert_eq!(
        refused.to_string(),
        "The custom prompt is 1,048,584 bytes; the limit is 1,048,576 bytes (1 MiB)."
    );
    assert_eq!(fs::read_to_string(document).unwrap(), original);
}

/// The launcher's `system_prompt` imports byte for byte up to the custom
/// prompt limit, with characters its TOML escapes. One byte more stops the
/// review with the prompt's size, before anything is written.
#[test]
fn a_legacy_prompt_of_the_limit_imports_exactly_and_one_byte_more_stops_the_review() {
    let unit = "Quote \"names\" and C:\\paths\\ exactly.\u{7}\r\nCafé λ 🙂 stays.\n";
    let mut prompt = unit.repeat(MAX_SYSTEM_PROMPT_BYTES / unit.len());
    prompt.push_str(&"x".repeat(MAX_SYSTEM_PROMPT_BYTES - prompt.len()));
    let document = |prompt: &str| {
        let mut document = toml_edit::DocumentMut::new();
        document["system_prompt"] = toml_edit::value(prompt);
        document.to_string()
    };

    let root = tempfile::tempdir().unwrap();
    let source = source(root.path(), document(&prompt).as_bytes());
    let reviewed = source.inventory(InventoryLimits::default()).unwrap();
    let preferences = source.review_preferences(reviewed).unwrap();
    let mut settings = Settings::default();
    preferences.apply_global(&mut settings).unwrap();
    assert!(settings.system_prompt == prompt);
    let store = SettingsStore::open(root.path().join("quip config")).unwrap();
    store.initialize(settings).unwrap();
    assert!(store.load().unwrap().settings.system_prompt == prompt);

    let root = tempfile::tempdir().unwrap();
    prompt.push('x');
    let original = document(&prompt);
    let source = self::source(root.path(), original.as_bytes());
    let reviewed = source.inventory(InventoryLimits::default()).unwrap();
    let Err(refused) = source.review_preferences(reviewed) else {
        panic!("a prompt over the limit must stop the review");
    };
    assert_eq!(
        refused.to_string(),
        "The custom prompt is 1,048,577 bytes; the limit is 1,048,576 bytes (1 MiB)."
    );
    assert_eq!(
        fs::read_to_string(source.config.join("settings.toml")).unwrap(),
        original
    );
    let entries: Vec<_> = fs::read_dir(root.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries, ["old config"]);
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

/// What a `defaultTools` value in the agent's settings gives
/// `tools.default`, with the review's mapped and unmapped fields.
fn default_tools_review(agent: &str) -> (Option<Vec<String>>, Vec<String>, Vec<String>) {
    let root = tempfile::tempdir().unwrap();
    let preferences = review_agent(root.path(), agent).unwrap();
    let mut settings = Settings::default();
    preferences.apply_global(&mut settings).unwrap();
    let review = preferences.review;
    (
        settings.tools.default,
        review.mapped_fields,
        review.unmapped_fields,
    )
}

/// A `defaultTools` list becomes `tools.default` only when it leaves out a
/// built-in tool, so a list of every one keeps tools a later Quip adds.
/// Names outside the built-in tools stay on in Quip whatever the list says,
/// and the review names them as unmapped.
#[test]
fn default_tools_map_to_tools_default_only_when_they_leave_out_a_built_in_tool() {
    for list in [
        r#"["ls","find","grep","write","edit","bash","read","ext_tool"]"#,
        r#"["+ext_tool","-bash","+bash"]"#,
    ] {
        let (default, mapped, unmapped) =
            default_tools_review(&format!(r#"{{"defaultTools":{list}}}"#));
        assert_eq!(default, None, "{list}");
        assert_eq!(mapped, names(&["agent.defaultTools"]), "{list}");
        assert_eq!(unmapped, names(&["agent.defaultTools.ext_tool"]), "{list}");
    }

    for (list, expected) in [
        (
            r#"["read","bash","edit","write"]"#,
            &["read", "bash", "edit", "write"][..],
        ),
        // Only modifiers: kept as they are, so built-in tools a later Quip
        // adds stay on, without those of other tools.
        (r#"["-bash"]"#, &["-bash"]),
        (
            r#"["+ext_tool","-bash","-","+read","-grep"]"#,
            &["-bash", "+read", "-grep"],
        ),
        (r#"["ext_tool","+read"]"#, &["read"]),
        (r#"["grep","grep","+read"]"#, &["grep", "read"]),
        ("[]", &[]),
    ] {
        let (default, mapped, _) = default_tools_review(&format!(r#"{{"defaultTools":{list}}}"#));
        assert_eq!(default, Some(names(expected)), "{list}");
        assert_eq!(mapped, names(&["agent.defaultTools"]), "{list}");
    }

    // No list leaves the defaults and is not reviewed.
    let (default, mapped, unmapped) = default_tools_review("{}");
    assert_eq!(default, None);
    assert!(mapped.is_empty() && unmapped.is_empty());

    // As the agent reads it, a value that is not a list, null included, is
    // an empty list, and entries that are not text are skipped. The rest of
    // the settings still import.
    for (value, expected) in [
        ("null", &[][..]),
        (r#""read""#, &[]),
        ("3", &[]),
        (r#"["read",3,null]"#, &["read"]),
    ] {
        let (default, mapped, _) = default_tools_review(&format!(
            r#"{{"defaultTools":{value},"externalEditor":"vi"}}"#
        ));
        assert_eq!(default, Some(names(expected)), "{value}");
        assert_eq!(
            mapped,
            names(&["agent.defaultTools", "agent.externalEditor"]),
            "{value}"
        );
    }
}

#[test]
fn agent_preferences_map_onto_quip_settings_by_the_import_table() {
    let root = tempfile::tempdir().unwrap();
    let agent = json!({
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
    let preferences = review_agent(root.path(), &agent.to_string()).unwrap();
    assert_eq!(
        preferences.review.mapped_fields,
        names(&[
            "agent.autocompleteMaxVisible",
            "agent.compaction.enabled",
            "agent.compaction.keepRecentTokens",
            "agent.compaction.reserveTokens",
            "agent.defaultThinkingLevel",
            "agent.doubleEscapeAction",
            "agent.editorPaddingX",
            "agent.externalEditor",
            "agent.hideThinkingBlock",
            "agent.images.autoResize",
            "agent.images.blockImages",
            "agent.modelThinkingLevels.omlx/qwen4-standard",
            "agent.modelThinkingLevels.openrouter/qwen4-abliterated",
            "agent.quietStartup",
            "agent.treeFilterMode",
            "agent.tuiMode",
        ])
    );
    assert_eq!(preferences.review.unmapped_fields, names(&["agent.theme"]));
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
    // The agent's level for a model replaces Quip's; Quip's other models keep theirs.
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
            reconstruction_tokens: None,
            recent_tool_tokens: None,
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
            skill_commands: true,
            copy_on_select: true,
            terminal: TerminalPreferences::default(),
        }
    );
    assert_eq!(
        quip.images,
        ImagePreferences {
            auto_resize: false,
            block_images: true,
        }
    );

    // The agent's other values for the same keys, including its defaults, replace
    // Quip's as well.
    let agent = json!({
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
    review_agent(root.path(), &agent.to_string())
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
fn bundled_compaction_budgets_of_the_earlier_install_keep_quip_automatic() {
    let root = tempfile::tempdir().unwrap();
    let preferences = review_agent(root.path(), LEGACY_BUNDLED).unwrap();
    // The review lists the bundled budgets as unmapped, since nothing is
    // written for them. Its retry values are Quip's defaults and map fully.
    assert_eq!(
        preferences.review.mapped_fields,
        names(&[
            "agent.compaction.enabled",
            "agent.defaultThinkingLevel",
            "agent.defaultTools",
            "agent.retry.baseDelayMs",
            "agent.retry.enabled",
            "agent.retry.maxAgentDelayMs",
            "agent.retry.maxRetries",
            "agent.retry.provider.maxRetries",
        ])
    );
    assert_eq!(
        preferences.review.unmapped_fields,
        names(&[
            "agent.$schema",
            "agent.branchSummary",
            "agent.cacheWarming",
            "agent.compaction.keepRecentTokens (previous setup's default)",
            "agent.compaction.reserveTokens (previous setup's default)",
            "agent.defaultModel",
            "agent.defaultProvider",
            "agent.enableAnalytics",
            "agent.enabledModels",
            "agent.extensions",
            "agent.httpIdleTimeoutMs",
        ])
    );
    let mut quip = Settings::default();
    preferences.apply_global(&mut quip).unwrap();
    assert_eq!(quip.context, ContextPreferences::default());
    assert_eq!(quip.thinking.default, Some(ThinkingLevel::High));
    assert_eq!(quip.retry, RetrySettings::default());
    let document = quip.to_toml().unwrap();
    assert!(!document.contains("[context]"), "{document}");
    assert!(!document.contains("retry"), "{document}");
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
            .contains(&"agent.compaction.reserveTokens".to_owned())
    );
    preferences.apply_global(&mut quip).unwrap();
    assert_eq!(quip.context.reserve_tokens, Some(32_768));
    assert_eq!(quip.context.keep_recent_tokens, Some(4_096));

    // JavaScript reads 65536.0 as 65536, so it is the bundled value too.
    let agent = json!({ "compaction": { "reserveTokens": 65_536.0, "keepRecentTokens": 16_384 } });
    let root = tempfile::tempdir().unwrap();
    let preferences = review_agent(root.path(), &agent.to_string()).unwrap();
    assert!(preferences.review.mapped_fields.is_empty());
    assert_eq!(
        preferences.review.unmapped_fields,
        names(&[
            "agent.compaction.keepRecentTokens (previous setup's default)",
            "agent.compaction.reserveTokens (previous setup's default)",
        ])
    );
    let mut quip = Settings::default();
    preferences.apply_global(&mut quip).unwrap();
    assert_eq!(quip.context, ContextPreferences::default());
}

#[test]
fn agent_values_quip_cannot_take_are_reported_with_the_reason_and_never_clamped() {
    let root = tempfile::tempdir().unwrap();
    let agent = json!({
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
    let preferences = review_agent(root.path(), &agent.to_string()).unwrap();
    assert_eq!(
        preferences.review.mapped_fields,
        names(&["agent.modelThinkingLevels.omlx/qwen4-standard"])
    );
    assert_eq!(
        preferences.review.unmapped_fields,
        names(&[
            "agent.autocompleteMaxVisible (out of range)",
            "agent.compaction.keepRecentTokens (out of range)",
            "agent.compaction.modelOverrides",
            "agent.compaction.reserveTokens (out of range)",
            "agent.defaultThinkingLevel (out of range)",
            "agent.doubleEscapeAction (out of range)",
            "agent.editorPaddingX (out of range)",
            "agent.images.maxWidth",
            "agent.modelThinkingLevels.<model> (not a Quip model)",
            "agent.modelThinkingLevels.llama/qwen4-standard (conflicting level)",
            "agent.modelThinkingLevels.omlx/local-qwen4 (not a Quip model)",
            "agent.modelThinkingLevels.omlx/qwen4-abliterated (out of range)",
            "agent.quietStartup (out of range)",
            "agent.treeFilterMode (out of range)",
            "agent.tuiMode (out of range)",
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

    for (agent, unmapped) in [
        (json!({ "editorPaddingX": -1 }), "agent.editorPaddingX"),
        (json!({ "editorPaddingX": 1.5 }), "agent.editorPaddingX"),
        (
            json!({ "autocompleteMaxVisible": 2 }),
            "agent.autocompleteMaxVisible",
        ),
        (
            json!({ "autocompleteMaxVisible": 300 }),
            "agent.autocompleteMaxVisible",
        ),
        (
            json!({ "compaction": { "reserveTokens": 16_777_217 } }),
            "agent.compaction.reserveTokens",
        ),
        (
            json!({ "compaction": { "keepRecentTokens": 0 } }),
            "agent.compaction.keepRecentTokens",
        ),
        (
            json!({ "compaction": { "keepRecentTokens": -16_384 } }),
            "agent.compaction.keepRecentTokens",
        ),
        (
            json!({ "compaction": { "reserveTokens": 65_536.5 } }),
            "agent.compaction.reserveTokens",
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let preferences = review_agent(root.path(), &agent.to_string()).unwrap();
        assert!(preferences.review.mapped_fields.is_empty(), "{agent}");
        assert_eq!(
            preferences.review.unmapped_fields,
            [format!("{unmapped} (out of range)")],
            "{agent}"
        );
        let mut quip = Settings::default();
        preferences.apply_global(&mut quip).unwrap();
        assert_eq!(
            quip.to_toml().unwrap(),
            Settings::default().to_toml().unwrap(),
            "{agent}"
        );
    }
}

#[test]
fn the_review_names_only_quip_models_among_agent_per_model_levels() {
    let root = tempfile::tempdir().unwrap();
    let agent = json!({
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
    let preferences = review_agent(root.path(), &agent.to_string()).unwrap();
    // A catalog model keeps its name behind a provider that is not a plain
    // name.
    assert_eq!(
        preferences.review.mapped_fields,
        names(&["agent.modelThinkingLevels.<provider>/qwen4-abliterated"])
    );
    // The earlier install's own aliases for Quip's model are public; other models are
    // not named.
    assert_eq!(
        preferences.review.unmapped_fields,
        names(&[
            "agent.modelThinkingLevels.<model> (not a Quip model)",
            "agent.modelThinkingLevels.omlx/local-qwen4 (not a Quip model)",
            "agent.modelThinkingLevels.omlx/local-qwen4-2 (not a Quip model)",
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
fn dotted_agent_keys_reach_no_row_inside_an_object() {
    // The agent reads `settings.compaction?.enabled`, never a top-level
    // "compaction.enabled", and no key named "*".
    let root = tempfile::tempdir().unwrap();
    let agent = json!({
        "compaction.enabled": false,
        "images.blockImages": true,
        "modelThinkingLevels.*": "high",
        "modelThinkingLevels.omlx/qwen4-standard": "low",
        "retry.provider": { "maxRetries": 0 },
        "compaction": { "images.blockImages": true },
        "modelThinkingLevels": { "*": "low" },
        "retry": { "provider.maxRetries": 0, "*": false },
    });
    let preferences = review_agent(root.path(), &agent.to_string()).unwrap();
    assert!(preferences.review.mapped_fields.is_empty());
    assert_eq!(
        preferences.review.unmapped_fields,
        names(&[
            "agent.<nonstandard field name>",
            "agent.compaction.<nonstandard field name>",
            "agent.modelThinkingLevels.<model> (not a Quip model)",
            "agent.retry.<nonstandard field name>",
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
fn agent_values_of_the_wrong_type_stop_the_import_and_null_values_are_unset() {
    for (agent, name) in [
        (json!({ "externalEditor": ["vim"] }), "agent.externalEditor"),
        (
            json!({ "defaultThinkingLevel": 4 }),
            "agent.defaultThinkingLevel",
        ),
        (
            json!({ "modelThinkingLevels": ["omlx/qwen4-standard"] }),
            "agent.modelThinkingLevels",
        ),
        (
            json!({ "modelThinkingLevels": { "omlx/local-qwen4": 3 } }),
            "agent.modelThinkingLevels.omlx/local-qwen4",
        ),
        (
            json!({ "modelThinkingLevels": { "corp/secret-model": 3 } }),
            "agent.modelThinkingLevels.<model>",
        ),
        (json!({ "compaction": true }), "agent.compaction"),
        (
            json!({ "compaction": { "enabled": "yes" } }),
            "agent.compaction.enabled",
        ),
        (
            json!({ "compaction": { "reserveTokens": "65536" } }),
            "agent.compaction.reserveTokens",
        ),
        (
            json!({ "hideThinkingBlock": "true" }),
            "agent.hideThinkingBlock",
        ),
        (json!({ "quietStartup": 1 }), "agent.quietStartup"),
        (json!({ "quietStartup": 0 }), "agent.quietStartup"),
        (
            json!({ "doubleEscapeAction": false }),
            "agent.doubleEscapeAction",
        ),
        (
            json!({ "treeFilterMode": ["default"] }),
            "agent.treeFilterMode",
        ),
        (json!({ "editorPaddingX": "2" }), "agent.editorPaddingX"),
        (
            json!({ "autocompleteMaxVisible": true }),
            "agent.autocompleteMaxVisible",
        ),
        (json!({ "tuiMode": false }), "agent.tuiMode"),
        (json!({ "tuiMode": 1 }), "agent.tuiMode"),
        (json!({ "images": "blocked" }), "agent.images"),
        (json!({ "images": [] }), "agent.images"),
        (
            json!({ "images": { "blockImages": 1 } }),
            "agent.images.blockImages",
        ),
        (json!({ "retry": true }), "agent.retry"),
        (json!({ "retry": [2] }), "agent.retry"),
        (
            json!({ "retry": { "enabled": "yes" } }),
            "agent.retry.enabled",
        ),
        (
            json!({ "retry": { "maxRetries": "3" } }),
            "agent.retry.maxRetries",
        ),
        (
            json!({ "retry": { "baseDelayMs": [2000] } }),
            "agent.retry.baseDelayMs",
        ),
        (
            json!({ "retry": { "maxAgentDelayMs": false } }),
            "agent.retry.maxAgentDelayMs",
        ),
        (
            json!({ "retry": { "provider": 0 } }),
            "agent.retry.provider",
        ),
        (
            json!({ "retry": { "provider": { "maxRetries": "0" } } }),
            "agent.retry.provider.maxRetries",
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        // The other keys of a long file do not hide which one is wrong.
        let mut file = json!({ "theme": "dark", "editorPaddingX": 1, "tuiMode": "regular" });
        file.as_object_mut()
            .unwrap()
            .extend(agent.as_object().unwrap().clone());
        let Err(error) = review_agent(root.path(), &file.to_string()) else {
            panic!("{agent} was accepted");
        };
        assert!(
            matches!(&error, SettingsImportError::WrongJsonType(found) if found == name),
            "{agent}: {error:?}"
        );
        assert_eq!(
            error.to_string(),
            format!("settings.json: {name} has the wrong JSON type"),
        );
    }
    // A file that is not a JSON object is still malformed as a whole.
    for agent in ["{", "[]", "\"settings\""] {
        let root = tempfile::tempdir().unwrap();
        assert!(
            matches!(
                review_agent(root.path(), agent),
                Err(SettingsImportError::InvalidSettings(
                    SettingsSourceKind::Agent
                ))
            ),
            "{agent}"
        );
    }

    let root = tempfile::tempdir().unwrap();
    let agent = json!({
        "editorPaddingX": null,
        "compaction": null,
        "images": { "blockImages": null },
        "modelThinkingLevels": { "omlx/qwen4-standard": null },
        "retry": { "maxRetries": null, "provider": { "maxRetries": null } },
    });
    let preferences = review_agent(root.path(), &agent.to_string()).unwrap();
    assert!(preferences.review.mapped_fields.is_empty());
    assert!(preferences.review.unmapped_fields.is_empty());
}

#[test]
fn imported_agent_preferences_change_leaves_of_a_saved_file_and_keep_its_comments() {
    let root = tempfile::tempdir().unwrap();
    let store = SettingsStore::open(root.path().join("quip config")).unwrap();
    let initial = store.initialize(Settings::default()).unwrap();
    let document = "\
# Quip settings kept by hand.
schema_version = 1
revision = 1

[execution]
mode = \"journal_only\" # No model yet.

# The editor padding.
[ui]
editor_padding_x = 1 # One cell.
";
    let saved = store.update_document(&initial.stamp, document).unwrap();
    let agent = json!({
        "editorPaddingX": 2,
        "tuiMode": "regular",
        "compaction": { "enabled": false },
        "modelThinkingLevels": { "omlx/qwen4-standard": "xhigh" },
    });
    let preferences = review_agent(root.path(), &agent.to_string()).unwrap();
    let mut settings = saved.settings.clone();
    preferences.apply_global(&mut settings).unwrap();
    // Setup saves the imported settings through the same merge.
    let updated = store.update(&saved.stamp, settings).unwrap();
    for comment in [
        "# Quip settings kept by hand.",
        "mode = \"journal_only\" # No model yet.",
        "# The editor padding.\n[ui]",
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

/// The review checks the agent's `retry` values that `[retry]` has as one
/// table, Quip's defaults with the values laid over them, and the import
/// lays the values it mapped over the saved `[retry]`. A table Quip cannot
/// take keeps Quip's own, and its values are reported out of range.
/// Nothing is clamped and the import goes on.
#[test]
fn retry_values_are_checked_as_one_table_and_laid_over_the_saved_one() {
    /// Reviews `agent` and applies it over a Quip table that differs from
    /// the defaults, returning the review's lists and the table.
    fn retry_review(agent: &Value) -> (Vec<String>, Vec<String>, RetrySettings) {
        retry_review_over(agent, SAVED)
    }
    /// Reviews `agent` and applies it over `saved`.
    fn retry_review_over(
        agent: &Value,
        saved: RetrySettings,
    ) -> (Vec<String>, Vec<String>, RetrySettings) {
        let root = tempfile::tempdir().unwrap();
        let preferences = review_agent(root.path(), &agent.to_string()).unwrap();
        let mut quip = Settings {
            retry: saved,
            ..Settings::default()
        };
        preferences.apply_global(&mut quip).unwrap();
        (
            preferences.review.mapped_fields,
            preferences.review.unmapped_fields,
            quip.retry,
        )
    }
    const SAVED: RetrySettings = RetrySettings {
        enabled: true,
        max_retries: 4,
        base_delay_ms: 500,
        max_delay_ms: 8_000,
    };

    let (mapped, unmapped, retry) = retry_review(&json!({
        "retry": {
            "enabled": false,
            "maxRetries": 5,
            "baseDelayMs": 1500.0,
            "maxAgentDelayMs": 30_000,
            "provider": { "maxRetries": 0 },
        },
    }));
    assert_eq!(
        mapped,
        names(&[
            "agent.retry.baseDelayMs",
            "agent.retry.enabled",
            "agent.retry.maxAgentDelayMs",
            "agent.retry.maxRetries",
            "agent.retry.provider.maxRetries",
        ])
    );
    assert!(unmapped.is_empty(), "{unmapped:?}");
    assert_eq!(
        retry,
        RetrySettings {
            enabled: false,
            max_retries: 5,
            base_delay_ms: 1_500,
            max_delay_ms: 30_000,
        }
    );
    let document = Settings {
        retry,
        ..Settings::default()
    }
    .to_toml()
    .unwrap();
    assert!(
        document.contains(
            "[retry]\nenabled = false\nmax_retries = 5\nbase_delay_ms = 1500\nmax_delay_ms = 30000"
        ),
        "{document}"
    );

    // Values the file leaves out keep those saved in Quip, and over Quip's
    // defaults its defaults, never the agent's own 3 retries and 60 seconds.
    let (mapped, _, retry) = retry_review(&json!({ "retry": { "maxRetries": 3 } }));
    assert_eq!(mapped, names(&["agent.retry.maxRetries"]));
    assert_eq!(
        retry,
        RetrySettings {
            max_retries: 3,
            ..SAVED
        }
    );
    let (_, _, retry) = retry_review_over(
        &json!({ "retry": { "maxRetries": 3 } }),
        RetrySettings::default(),
    );
    assert_eq!(
        retry,
        RetrySettings {
            max_retries: 3,
            ..RetrySettings::default()
        }
    );
    // A file that repeats a saved value changes nothing.
    let saved = RetrySettings {
        max_delay_ms: 30_000,
        ..SAVED
    };
    let (mapped, unmapped, retry) =
        retry_review_over(&json!({ "retry": { "enabled": true } }), saved);
    assert_eq!(mapped, names(&["agent.retry.enabled"]));
    assert!(unmapped.is_empty(), "{unmapped:?}");
    assert_eq!(retry, saved);

    // A saved delay that cannot hold with a given one takes Quip's default,
    // as the review checked it, and the given values all apply: here an
    // 8-second saved cap under a 9-second first delay, and a 30-second
    // saved first delay over a 5-second cap.
    let (mapped, unmapped, retry) = retry_review(&json!({
        "retry": { "enabled": false, "maxRetries": 3, "baseDelayMs": 9_000 },
    }));
    assert_eq!(
        mapped,
        names(&[
            "agent.retry.baseDelayMs",
            "agent.retry.enabled",
            "agent.retry.maxRetries",
        ])
    );
    assert!(unmapped.is_empty(), "{unmapped:?}");
    assert_eq!(
        retry,
        RetrySettings {
            enabled: false,
            max_retries: 3,
            base_delay_ms: 9_000,
            max_delay_ms: RetrySettings::default().max_delay_ms,
        }
    );
    let (mapped, unmapped, retry) = retry_review_over(
        &json!({ "retry": { "maxAgentDelayMs": 5_000 } }),
        RetrySettings {
            base_delay_ms: 30_000,
            max_delay_ms: 60_000,
            ..SAVED
        },
    );
    assert_eq!(mapped, names(&["agent.retry.maxAgentDelayMs"]));
    assert!(unmapped.is_empty(), "{unmapped:?}");
    assert_eq!(
        retry,
        RetrySettings {
            base_delay_ms: RetrySettings::default().base_delay_ms,
            max_delay_ms: 5_000,
            ..SAVED
        }
    );

    // A file without retry values, or with only the provider's, keeps the
    // table saved in Quip.
    for agent in [
        json!({}),
        json!({ "retry": {} }),
        json!({ "retry": { "provider": { "maxRetries": 0 } } }),
    ] {
        let (_, unmapped, retry) = retry_review(&agent);
        assert!(unmapped.is_empty(), "{agent}: {unmapped:?}");
        assert_eq!(retry, SAVED, "{agent}");
    }

    // Quip has no retries inside the provider, so only `0` maps there; the
    // provider's other values and unknown keys are listed by their names.
    let (mapped, unmapped, retry) = retry_review(&json!({
        "retry": {
            "enabled": false,
            "provider": { "maxRetries": 2, "timeoutMs": 60_000, "maxRetryDelayMs": 0 },
            "jitter": true,
        },
    }));
    assert_eq!(mapped, names(&["agent.retry.enabled"]));
    assert_eq!(
        unmapped,
        names(&[
            "agent.retry.jitter",
            "agent.retry.provider.maxRetries (out of range)",
            "agent.retry.provider.maxRetryDelayMs",
            "agent.retry.provider.timeoutMs",
        ])
    );
    assert_eq!(
        retry,
        RetrySettings {
            enabled: false,
            ..SAVED
        }
    );

    // A table Quip cannot take: too many retries, a first delay outside
    // 100 ms to one minute, a cap below the first delay (Quip's default cap
    // is 10 seconds), a cap above ten minutes, and numbers that are not
    // whole numbers or that no count holds.
    for retry_values in [
        json!({ "maxRetries": 50, "enabled": true }),
        json!({ "baseDelayMs": 70_000, "maxAgentDelayMs": 600_000 }),
        json!({ "baseDelayMs": 50 }),
        json!({ "baseDelayMs": 20_000 }),
        json!({ "baseDelayMs": 4_000, "maxAgentDelayMs": 3_000 }),
        json!({ "maxAgentDelayMs": 600_001 }),
        json!({ "maxRetries": -1, "enabled": false }),
        json!({ "maxRetries": 1.5 }),
        json!({ "maxRetries": 5_000_000_000_u64 }),
    ] {
        let mut file = json!({ "provider": { "maxRetries": 0 } });
        file.as_object_mut()
            .unwrap()
            .extend(retry_values.as_object().unwrap().clone());
        let (mapped, unmapped, retry) = retry_review(&json!({ "retry": file }));
        assert_eq!(
            mapped,
            names(&["agent.retry.provider.maxRetries"]),
            "{retry_values}"
        );
        let mut expected: Vec<String> = retry_values
            .as_object()
            .unwrap()
            .keys()
            .map(|key| format!("agent.retry.{key} (out of range)"))
            .collect();
        expected.sort_unstable();
        assert_eq!(unmapped, expected, "{retry_values}");
        assert_eq!(retry, SAVED, "{retry_values}");
    }
}

#[test]
fn queue_skill_and_terminal_preferences_import_the_earlier_spellings_and_floor_width() {
    use quip_types::{AutoBool, ImageProtocolPreference, QueueMode};
    for (width, expected) in [(72.9, 72), (-4.0, 1), (0.0, 1), (512.7, 512)] {
        let root = tempfile::tempdir().unwrap();
        let input = json!({
            "queueMode":"all", "followUpMode":"all", "skills":{"enableSkillCommands":false},
            "fullscreenCopyOnSelect":false,
            "terminal":{"showImages":false,"imageWidthCells":width,"images":"kitty",
                        "hyperlinks":true,"trueColor":false}
        });
        let prefs = review_agent(root.path(), &input.to_string()).unwrap();
        assert_eq!(prefs.review.mapped_fields.len(), 9);
        let mut saved = Settings::default();
        prefs.apply_global(&mut saved).unwrap();
        assert_eq!(
            (saved.steering_mode, saved.follow_up_mode),
            (QueueMode::All, QueueMode::All)
        );
        assert!(!saved.ui.skill_commands);
        assert!(!saved.ui.copy_on_select);
        assert_eq!(
            saved.ui.terminal,
            TerminalPreferences {
                show_images: false,
                image_width_cells: expected,
                images: ImageProtocolPreference::Kitty,
                hyperlinks: AutoBool::On,
                true_color: AutoBool::Off
            }
        );
    }
}

#[test]
fn current_names_win_even_when_invalid_and_unrepresentable_fields_stay_unmapped() {
    use quip_types::{ImageProtocolPreference, QueueMode};
    let root = tempfile::tempdir().unwrap();
    let input = json!({
        "queueMode":"all", "steeringMode":"one-at-a-time", "followUpMode":"unknown",
        "skills":{"enableSkillCommands":false}, "enableSkillCommands":true,
        "terminal":{"images":false,"imageWidthCells":513,"showImages":"yes","trueColor":"auto"}
    });
    let prefs = review_agent(root.path(), &input.to_string()).unwrap();
    let mut saved = Settings {
        steering_mode: QueueMode::All,
        ..Settings::default()
    };
    saved.ui.skill_commands = false;
    saved.ui.terminal.image_width_cells = 80;
    prefs.apply_global(&mut saved).unwrap();
    assert_eq!(saved.steering_mode, QueueMode::OneAtATime);
    assert_eq!(saved.ui.terminal.images, ImageProtocolPreference::Off);
    assert_eq!(saved.ui.terminal.image_width_cells, 80);
    assert!(saved.ui.skill_commands);
    assert!(saved.ui.terminal.show_images);
    assert_eq!(prefs.review.unmapped_fields.len(), 6);
    for input in [
        json!({"steeringMode":"bad","queueMode":"all","skills":["somewhere"]}),
        json!({"steeringMode":{"all":null},"queueMode":"all","followUpMode": {"all":null}}),
        json!({"steeringMode":null,"queueMode":"all","skills":{"enableSkillCommands":false},"enableSkillCommands":null}),
    ] {
        let prefs = review_agent(root.path(), &input.to_string()).unwrap();
        prefs.apply_global(&mut saved).unwrap();
        assert_eq!(saved.steering_mode, QueueMode::OneAtATime);
        assert_eq!(saved.follow_up_mode, QueueMode::All);
        assert!(saved.ui.skill_commands);
    }
}

#[test]
fn an_unrecognized_terminal_value_preserves_other_imported_settings() {
    let root = tempfile::tempdir().unwrap();
    let input = json!({"terminal":false, "followUpMode":"one-at-a-time"});
    let prefs = review_agent(root.path(), &input.to_string()).unwrap();
    assert_eq!(prefs.review.unmapped_fields, ["agent.terminal"]);
    let mut saved = Settings::default();
    prefs.apply_global(&mut saved).unwrap();
    assert_eq!(saved.follow_up_mode, quip_types::QueueMode::OneAtATime);
    assert_eq!(saved.ui.terminal, TerminalPreferences::default());
}
