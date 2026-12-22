#![cfg(feature = "server")]
//! Settings schema 1 grows by adding tables. Documents written before the
//! preference tables load unchanged, unknown tables are still refused, and
//! typed updates change leaves without disturbing the user's comments.

use quip_runtime::{
    APPLIED_RECORD_VERSION, ApplyClass, MAX_SETTINGS_BYTES, RetrySettings, SETTINGS_SCHEMA_VERSION,
    Settings, SettingsError, SettingsSnapshot, SettingsStore, settings::apply::changes,
};
use quip_types::{
    AutoBool, CommandId, ContextPreferences, DaemonIdentity, DoubleEscapeAction,
    ImageProtocolPreference, QueueMode, QueueModes, QuietStartup, TerminalPreferences,
    ThinkingLevel, TreeFilterMode, TuiMode,
};
use std::{fs, os::unix::fs::DirBuilderExt, path::Path};

const COMMENTED: &str = include_str!("fixtures/settings/v1-commented.toml");
const PREFERENCES: &str = include_str!("fixtures/settings/v1-preferences.toml");

/// A store whose settings file holds `document` exactly, at revision 1.
fn store_with(root: &Path, document: &str) -> (SettingsStore, SettingsSnapshot) {
    let store = SettingsStore::open(root.join("config")).unwrap();
    let initial = store.initialize(Settings::default()).unwrap();
    let saved = store.update_document(&initial.stamp, document).unwrap();
    (store, saved)
}

fn settings_file(root: &Path) -> std::path::PathBuf {
    root.join("config/settings.toml")
}

#[test]
fn schema_one_documents_load_with_and_without_the_preference_tables() {
    assert_eq!(SETTINGS_SCHEMA_VERSION, 1);
    let plain = Settings::from_toml(COMMENTED).unwrap();
    assert_eq!(plain.context, ContextPreferences::default());
    assert!(plain.thinking.is_default() && plain.goals.is_default());
    assert!(plain.ui.is_default() && plain.images.is_default());
    assert!(plain.retry.is_default());
    // Default tables are never written.
    for table in [
        "[context]",
        "[thinking]",
        "[goals]",
        "[ui]",
        "[images]",
        "[retry]",
    ] {
        assert!(!plain.to_toml().unwrap().contains(table), "{table}");
    }

    let settings = Settings::from_toml(PREFERENCES).unwrap();
    assert!(!settings.context.auto_compaction);
    assert_eq!(settings.context.reserve_tokens, Some(32_768));
    assert_eq!(settings.context.keep_recent_tokens, None);
    assert_eq!(settings.context.reconstruction_tokens, None);
    assert_eq!(settings.context.recent_tool_tokens, None);
    assert_eq!(settings.thinking.default, Some(ThinkingLevel::Xhigh));
    assert_eq!(
        settings.thinking.models.get("qwen3.5").map(String::as_str),
        Some("medium")
    );
    assert!(!settings.goals.resume_after_restart);
    assert_eq!(settings.ui.tui_mode, TuiMode::Regular);
    assert_eq!(settings.ui.double_escape_action, DoubleEscapeAction::Fork);
    assert_eq!(settings.ui.tree_filter_mode, TreeFilterMode::NoTools);
    assert_eq!(settings.ui.quiet_startup, QuietStartup::Header);
    assert_eq!(settings.ui.editor_padding_x, 2);
    assert_eq!(settings.ui.autocomplete_max_visible, 10);
    assert!(!settings.ui.skill_commands && !settings.ui.copy_on_select);
    assert_eq!(
        settings.ui.terminal,
        TerminalPreferences {
            show_images: false,
            image_width_cells: 120,
            images: ImageProtocolPreference::Kitty,
            hyperlinks: AutoBool::On,
            true_color: AutoBool::Off,
        }
    );
    assert!(!settings.images.auto_resize && settings.images.block_images);
    assert_eq!(
        settings.retry,
        RetrySettings {
            max_retries: 3,
            max_delay_ms: 20_000,
            ..RetrySettings::default()
        }
    );
    assert_eq!(
        Settings::from_toml(&settings.to_toml().unwrap()).unwrap(),
        settings
    );
    for (text, expected) in [
        ("true", QuietStartup::On),
        ("false", QuietStartup::Off),
        ("\"header\"", QuietStartup::Header),
    ] {
        let document = format!("{COMMENTED}\n[ui]\nquiet_startup = {text}\n");
        assert_eq!(
            Settings::from_toml(&document).unwrap().ui.quiet_startup,
            expected
        );
    }

    // The saved default takes the levels that Quip's models lack, too.
    for level in ["minimal", "medium", "max"] {
        let document = format!("{COMMENTED}\n[thinking]\ndefault = \"{level}\"\n");
        let settings = Settings::from_toml(&document).unwrap();
        assert_eq!(settings.thinking.default, ThinkingLevel::parse(level));
        assert!(
            settings
                .to_toml()
                .unwrap()
                .contains(&format!("default = \"{level}\""))
        );
    }

    // Loading never rewrites the file.
    let root = tempfile::tempdir().unwrap();
    let (store, saved) = store_with(root.path(), PREFERENCES);
    let bytes = fs::read(settings_file(root.path())).unwrap();
    assert_eq!(store.load().unwrap().toml, saved.toml);
    assert_eq!(fs::read(settings_file(root.path())).unwrap(), bytes);
}

#[test]
fn unknown_tables_and_keys_are_still_refused_by_name() {
    let root = tempfile::tempdir().unwrap();
    let (store, saved) = store_with(root.path(), COMMENTED);
    let before = fs::read(settings_file(root.path())).unwrap();
    for (addition, name) in [
        // A table another build may add later.
        ("[telemetry]\nenabled = true\n", "telemetry"),
        ("[retry]\nattempts = 2\n", "attempts"),
        // The theme belongs to [appearance].
        ("[ui]\ntheme = \"dark\"\n", "theme"),
        ("[context]\nauto_compact = false\n", "auto_compact"),
        ("[images]\nresize = true\n", "resize"),
        ("[ui.terminal]\nclear_on_shrink = true\n", "clear_on_shrink"),
    ] {
        let document = format!("{COMMENTED}\n{addition}");
        let error = store.update_document(&saved.stamp, &document).unwrap_err();
        assert!(
            matches!(&error, SettingsError::UnknownSetting(key) if key == name),
            "{error}"
        );
        assert_eq!(fs::read(settings_file(root.path())).unwrap(), before);
    }
}

#[test]
fn invalid_preference_values_are_refused_without_quoting_them() {
    for addition in [
        "[ui]\neditor_padding_x = 9\n",
        "[ui]\nautocomplete_max_visible = 2\n",
        "[ui]\nquiet_startup = \"on\"\n",
        "[ui]\ntui_mode = \"private-mode\"\n",
        "[ui]\nskill_commands = \"private\"\n",
        "[ui]\ncopy_on_select = \"private\"\n",
        "[ui.terminal]\nimage_width_cells = 0\n",
        "[ui.terminal]\nimage_width_cells = 513\n",
        "[ui.terminal]\nimages = true\n",
        "[ui.terminal]\nimages = \"private-protocol\"\n",
        "[ui.terminal]\nhyperlinks = \"private\"\n",
        "[ui.terminal]\ntrue_color = 1\n",
        "[context]\nreserve_tokens = 0\n",
        "[context]\nkeep_recent_tokens = 16777217\n",
        "[context]\nreconstruction_tokens = 0\n",
        "[context]\nreconstruction_tokens = 16777217\n",
        "[context]\nrecent_tool_tokens = 0\n",
        "[context]\nrecent_tool_tokens = 16777217\n",
        "[thinking]\ndefault = \"private-level\"\n",
        "[thinking.models]\n\"private model\" = \"Private Level\"\n",
    ] {
        let error = Settings::from_toml(&format!("{COMMENTED}\n{addition}")).unwrap_err();
        assert!(matches!(error, SettingsError::Invalid(_)), "{error}");
        assert!(!error.to_string().contains("private"), "{error}");
        assert!(!error.to_string().to_lowercase().contains("private"));
    }
}

#[test]
fn typed_updates_write_only_changed_preference_leaves_and_keep_comments() {
    let root = tempfile::tempdir().unwrap();
    let (store, saved) = store_with(root.path(), COMMENTED);
    let mut settings = saved.settings.clone();
    settings.ui.tui_mode = TuiMode::Regular;
    settings.ui.skill_commands = false;
    settings.context.keep_recent_tokens = Some(4_096);
    settings.context.reconstruction_tokens = Some(24_576);
    settings.context.recent_tool_tokens = Some(4_096);
    let changed = store.update(&saved.stamp, settings).unwrap();
    for comment in [
        "# Quip settings for this machine",
        "# Appended to the base prompt.",
        "# The model backend.",
        "# End of local settings.",
    ] {
        assert!(changed.toml.contains(comment), "lost {comment}");
    }
    assert!(changed.toml.contains("schema_version = 1\n"));
    assert!(
        changed
            .toml
            .contains("[ui]\ntui_mode = \"regular\"\nskill_commands = false\n")
    );
    assert!(
        changed
            .toml
            .contains("[context]\nkeep_recent_tokens = 4096\n")
    );
    assert!(changed.toml.contains("reconstruction_tokens = 24576\n"));
    assert!(changed.toml.contains("recent_tool_tokens = 4096\n"));
    for default in ["auto_compaction", "double_escape_action", "[thinking]"] {
        assert!(!changed.toml.contains(default), "{default}");
    }

    // A commented value returned to its default loses only its key.
    let commented = changed.toml.replace(
        "tui_mode = \"regular\"",
        "# Regular scrollback for this terminal.\ntui_mode = \"regular\" # Upstream name",
    );
    let commented = store.update_document(&changed.stamp, &commented).unwrap();
    let mut settings = commented.settings.clone();
    settings.ui.tui_mode = TuiMode::Fullscreen;
    settings.ui.skill_commands = true;
    settings.context.reconstruction_tokens = None;
    settings.context.recent_tool_tokens = None;
    let restored = store.update(&commented.stamp, settings).unwrap();
    assert!(!restored.toml.contains("tui_mode"));
    assert!(!restored.toml.contains("skill_commands"));
    assert!(
        restored
            .toml
            .contains("# Regular scrollback for this terminal.")
    );
    assert!(restored.toml.contains("# Upstream name"));
    assert!(restored.toml.contains("keep_recent_tokens = 4096"));
    assert!(!restored.toml.contains("reconstruction_tokens"));
    assert!(!restored.toml.contains("recent_tool_tokens"));
    assert!(restored.settings.ui.is_default());
}

#[test]
fn terminal_preferences_are_written_by_leaf_in_their_own_table() {
    let root = tempfile::tempdir().unwrap();
    let (store, saved) = store_with(root.path(), COMMENTED);
    let mut settings = saved.settings.clone();
    settings.ui.terminal.hyperlinks = AutoBool::Off;
    settings.ui.terminal.images = ImageProtocolPreference::Iterm2;
    let changed = store.update(&saved.stamp, settings).unwrap();
    assert!(
        changed
            .toml
            .contains("[ui.terminal]\nimages = \"iterm2\"\nhyperlinks = false\n"),
        "{}",
        changed.toml
    );
    for default in ["show_images", "image_width_cells", "true_color"] {
        assert!(!changed.toml.contains(default), "{default}");
    }
    assert!(changed.toml.contains("# End of local settings."));

    // A comment in the table survives a change beside it, and the table goes
    // when its last key returns to the default without a comment on it.
    let commented = changed
        .toml
        .replace("hyperlinks = false", "hyperlinks = false # No OSC 8 here.");
    let commented = store.update_document(&changed.stamp, &commented).unwrap();
    let mut settings = commented.settings.clone();
    settings.ui.terminal.images = ImageProtocolPreference::Auto;
    let narrowed = store.update(&commented.stamp, settings).unwrap();
    assert!(
        narrowed
            .toml
            .contains("hyperlinks = false # No OSC 8 here.")
    );
    assert!(!narrowed.toml.contains("images"));
    let mut settings = narrowed.settings.clone();
    settings.ui.terminal = TerminalPreferences::default();
    let restored = store.update(&narrowed.stamp, settings).unwrap();
    assert!(!restored.toml.contains("hyperlinks"));
    assert!(!restored.toml.contains("[ui"), "{}", restored.toml);
    assert!(
        restored.toml.contains("# No OSC 8 here."),
        "{}",
        restored.toml
    );
    assert!(restored.settings.ui.is_default());
}

/// A build from before `[ui.terminal]` refuses the table even when it is
/// empty, so a whole save drops it once it holds only defaults, unless a
/// comment sits on its header.
#[test]
fn an_emptied_terminal_table_is_removed_unless_it_carries_a_comment() {
    let root = tempfile::tempdir().unwrap();
    let before_end = |document: &str, table: &str| {
        document.replace(
            "# End of local settings.",
            &format!("{table}\n# End of local settings."),
        )
    };
    let document = before_end(COMMENTED, "[ui.terminal]\nhyperlinks = true\n");
    let (store, saved) = store_with(root.path(), &document);
    assert_eq!(saved.settings.ui.terminal.hyperlinks, AutoBool::On);
    let mut settings = saved.settings.clone();
    settings.ui.terminal = TerminalPreferences::default();
    let reset = store.update(&saved.stamp, settings).unwrap();
    assert!(!reset.toml.contains("[ui"), "{}", reset.toml);
    assert!(reset.toml.contains("# End of local settings."));

    // An empty table left by hand goes at the next save of anything else.
    let empty = store
        .update_document(&reset.stamp, &before_end(&reset.toml, "[ui.terminal]\n"))
        .unwrap();
    assert!(empty.toml.contains("[ui.terminal]"));
    let mut settings = empty.settings.clone();
    settings.external_editor = Some("vi".into());
    let saved = store.update(&empty.stamp, settings).unwrap();
    assert!(!saved.toml.contains("[ui"), "{}", saved.toml);

    // A comment on the header is the user's, so the table stays with it.
    let commented = store
        .update_document(
            &saved.stamp,
            &before_end(
                &saved.toml,
                "# Links off over SSH.\n[ui.terminal]\nhyperlinks = false\n",
            ),
        )
        .unwrap();
    let mut settings = commented.settings.clone();
    settings.ui.terminal.hyperlinks = AutoBool::Auto;
    let kept = store.update(&commented.stamp, settings).unwrap();
    assert!(
        kept.toml.contains("# Links off over SSH.\n[ui.terminal]\n"),
        "{}",
        kept.toml
    );
    assert!(!kept.toml.contains("hyperlinks"));
    assert!(kept.settings.ui.is_default());
}

#[test]
fn nested_preference_maps_merge_by_leaf_and_keep_their_comments() {
    let root = tempfile::tempdir().unwrap();
    let (store, saved) = store_with(root.path(), PREFERENCES);

    let mut settings = saved.settings.clone();
    settings
        .thinking
        .models
        .insert("claude-opus-5-5".into(), "max".into());
    settings.thinking.models.remove("local-qwen4");
    let changed = store.update(&saved.stamp, settings).unwrap();
    assert!(
        changed
            .toml
            .contains("# Per-model levels.\n[thinking.models]\n")
    );
    assert!(changed.toml.contains("# A dotted model ID needs quotes."));
    assert!(changed.toml.contains("\"qwen3.5\" = \"medium\""));
    assert!(changed.toml.contains("claude-opus-5-5 = \"max\""));
    assert!(!changed.toml.contains("local-qwen4"));
    assert!(changed.toml.contains("# Compact by hand."));

    // Emptying a map keeps its commented header, and the rest of its table.
    let mut settings = changed.settings.clone();
    settings.thinking.models.clear();
    settings.context = ContextPreferences::default();
    let emptied = store.update(&changed.stamp, settings).unwrap();
    assert!(
        emptied
            .toml
            .contains("# Per-model levels.\n[thinking.models]\n")
    );
    assert!(emptied.toml.contains("default = \"xhigh\""));
    assert!(emptied.toml.contains("# Context policy.\n[context]\n"));
    assert!(emptied.toml.contains("# Compact by hand."));
    assert!(!emptied.toml.contains("auto_compaction"));
    assert!(!emptied.toml.contains("reserve_tokens"));
    assert!(emptied.settings.thinking.models.is_empty());

    // Filling the empty map again adds the key under that header.
    let mut settings = emptied.settings.clone();
    settings
        .thinking
        .models
        .insert("local-qwen4".into(), "off".into());
    let refilled = store.update(&emptied.stamp, settings).unwrap();
    assert!(
        refilled
            .toml
            .contains("# Per-model levels.\n[thinking.models]\nlocal-qwen4 = \"off\"\n")
    );

    // The same holds for a map written before these tables existed.
    let locations = format!(
        "{COMMENTED}\n[model_storage]\n# Model directories on this machine.\n[model_storage.locations] # kept\n"
    );
    let saved = store.update_document(&refilled.stamp, &locations).unwrap();
    let mut settings = saved.settings.clone();
    let model = quip_models::catalog::DEFAULT_MODEL_ID.to_owned();
    settings
        .model_storage
        .locations
        .insert(model.clone(), "/fixture/models".into());
    let added = store.update(&saved.stamp, settings).unwrap();
    assert!(added.toml.contains("[model_storage.locations] # kept\n"));
    assert!(added.toml.contains("# Model directories on this machine."));
    let mut settings = added.settings.clone();
    settings.model_storage.locations.remove(&model);
    let removed = store.update(&added.stamp, settings).unwrap();
    assert!(removed.toml.contains("[model_storage.locations] # kept\n"));
    assert!(!removed.toml.contains("/fixture/models"));
}

/// `[retry]` joins schema 1 as an addition: its defaults are two retries
/// after 2 and 4 seconds, are never written and are no change when written
/// by hand; a save writes only the keys that differ; and a value out of
/// bounds is refused by its key, never quoted, with the file unchanged.
#[test]
fn the_retry_table_writes_only_changed_keys_and_bounds_its_values() {
    let defaults = RetrySettings::default();
    assert!(defaults.enabled);
    assert_eq!(
        (
            defaults.max_retries,
            defaults.base_delay_ms,
            defaults.max_delay_ms
        ),
        (2, 2_000, 10_000)
    );
    let plain = Settings::from_toml(COMMENTED).unwrap();
    let explicit = Settings::from_toml(&format!(
        "{COMMENTED}\n[retry]\nenabled = true\nmax_retries = 2\nbase_delay_ms = 2000\nmax_delay_ms = 10000\n"
    ))
    .unwrap();
    assert_eq!(explicit, plain);
    assert!(changes(&plain, &explicit).unwrap().is_empty());
    assert!(!explicit.to_toml().unwrap().contains("retry"));

    let root = tempfile::tempdir().unwrap();
    let (store, saved) = store_with(root.path(), COMMENTED);
    let mut settings = saved.settings.clone();
    settings.retry.enabled = false;
    let off = store.update(&saved.stamp, settings.clone()).unwrap();
    assert!(
        off.toml.contains("[retry]\nenabled = false\n"),
        "{}",
        off.toml
    );
    assert!(!off.toml.contains("max_retries"), "{}", off.toml);
    assert!(off.toml.contains("# End of local settings."));
    let change = changes(&saved.settings, &off.settings).unwrap();
    assert_eq!(
        change
            .iter()
            .map(|change| (change.path.as_str(), change.class))
            .collect::<Vec<_>>(),
        [("retry.enabled", ApplyClass::NextUse)]
    );
    let set = store
        .set(&off.stamp, "retry.max_delay_ms", Some("4000"))
        .unwrap();
    assert!(
        set.toml
            .contains("[retry]\nenabled = false\nmax_delay_ms = 4000\n"),
        "{}",
        set.toml
    );

    // Back at the defaults, the table goes, as a build before it refuses
    // even an empty one.
    let mut settings = set.settings.clone();
    settings.retry = RetrySettings::default();
    let restored = store.update(&set.stamp, settings).unwrap();
    assert!(!restored.toml.contains("retry"), "{}", restored.toml);
    assert_eq!(restored.settings, plain_with_revision(&plain, &restored));
    assert!(restored.toml.contains("# End of local settings."));
    let off = store
        .set(&restored.stamp, "retry.enabled", Some("false"))
        .unwrap();
    assert!(
        off.toml.contains("[retry]\nenabled = false\n"),
        "{}",
        off.toml
    );
    let restored = store
        .set(&off.stamp, "retry.enabled", Some("true"))
        .unwrap();
    assert!(!restored.toml.contains("retry"), "{}", restored.toml);

    let before = fs::read(settings_file(root.path())).unwrap();
    for (addition, key) in [
        ("max_retries = 77", "retry.max_retries"),
        ("base_delay_ms = 99", "retry.base_delay_ms"),
        ("base_delay_ms = 60001", "retry.base_delay_ms"),
        (
            "base_delay_ms = 5000\nmax_delay_ms = 4321",
            "retry.max_delay_ms",
        ),
        ("max_delay_ms = 600001", "retry.max_delay_ms"),
    ] {
        let document = format!("{}\n[retry]\n{addition}\n", restored.toml);
        let error = store
            .update_document(&restored.stamp, &document)
            .unwrap_err();
        let message = error.to_string();
        assert!(matches!(error, SettingsError::Invalid(_)), "{message}");
        assert!(message.contains(key), "{message}");
        let value = addition.rsplit(" = ").next().unwrap();
        assert!(!message.contains(value), "{message}");
        assert_eq!(fs::read(settings_file(root.path())).unwrap(), before);
    }
    for addition in ["enabled = \"no\"", "max_retries = -1"] {
        let document = format!("{}\n[retry]\n{addition}\n", restored.toml);
        let error = store
            .update_document(&restored.stamp, &document)
            .unwrap_err();
        assert!(matches!(error, SettingsError::Invalid(_)), "{error}");
    }
    let error = store
        .set(&restored.stamp, "retry.max_retries", Some("11"))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "invalid settings: retry.max_retries must be at most 10"
    );
    assert_eq!(fs::read(settings_file(root.path())).unwrap(), before);
}

/// Each queue mode omits its own default and round-trips the alternative.
#[test]
fn queue_modes_round_trip_only_nondefault_top_level_keys() {
    let plain = Settings::from_toml(COMMENTED).unwrap();
    assert_eq!(plain.queue_modes(), QueueModes::default());
    let explicit = Settings::from_toml(&COMMENTED.replace(
        "revision = 0\n",
        "revision = 0\nsteering_mode = \"all\"\nfollow_up_mode = \"all\"\n",
    ))
    .unwrap();
    assert_eq!(explicit, plain);
    assert!(changes(&plain, &explicit).unwrap().is_empty());
    assert!(!explicit.to_toml().unwrap().contains("_mode"));

    let root = tempfile::tempdir().unwrap();
    let (store, saved) = store_with(root.path(), COMMENTED);
    let steering = store
        .set(&saved.stamp, "steering_mode", Some("one-at-a-time"))
        .unwrap();
    assert_eq!(steering.settings.steering_mode, QueueMode::OneAtATime);
    assert_eq!(steering.settings.follow_up_mode, QueueMode::All);
    let (top, _) = steering.toml.split_once("[execution]").unwrap();
    assert!(
        top.contains("steering_mode = \"one-at-a-time\"\n"),
        "{}",
        steering.toml
    );
    assert!(steering.toml.contains("# End of local settings."));
    let change = changes(&saved.settings, &steering.settings).unwrap();
    assert_eq!(
        change
            .iter()
            .map(|change| (change.path.as_str(), change.class))
            .collect::<Vec<_>>(),
        [("steering_mode", ApplyClass::NextUse)]
    );

    let mut settings = steering.settings.clone();
    settings.follow_up_mode = QueueMode::OneAtATime;
    let both = store.update(&steering.stamp, settings.clone()).unwrap();
    assert_eq!(
        both.settings.queue_modes(),
        QueueModes {
            steering: QueueMode::OneAtATime,
            follow_up: QueueMode::OneAtATime,
        }
    );
    assert!(
        both.toml.contains("follow_up_mode = \"one-at-a-time\"\n"),
        "{}",
        both.toml
    );
    assert_eq!(Settings::from_toml(&both.toml).unwrap(), both.settings);

    // Setting the default removes the key; so does unsetting it.
    let reset = store
        .set(&both.stamp, "steering_mode", Some("all"))
        .unwrap();
    assert!(!reset.toml.contains("steering_mode"), "{}", reset.toml);
    let unset = store.set(&reset.stamp, "follow_up_mode", None).unwrap();
    assert!(!unset.toml.contains("_mode"), "{}", unset.toml);
    assert_eq!(unset.settings.queue_modes(), QueueModes::default());
    assert!(unset.toml.contains("# End of local settings."));

    let before = fs::read(settings_file(root.path())).unwrap();
    for value in ["both", "one_at_a_time", "All"] {
        assert!(
            store
                .set(&unset.stamp, "steering_mode", Some(value))
                .is_err()
        );
    }
    for document in [
        COMMENTED.replace("revision = 0\n", "revision = 0\nfollow_up_mode = true\n"),
        COMMENTED.replace("revision = 0\n", "revision = 0\nsteering_mode = \"each\"\n"),
    ] {
        assert!(store.update_document(&unset.stamp, &document).is_err());
    }
    assert_eq!(fs::read(settings_file(root.path())).unwrap(), before);
}

/// Each `[retry]` key is written exactly when it differs from its default.
/// The values are taken from the defaults rather than fixed, so the rule
/// holds whatever the baseline policy is, `enabled` included: a save that
/// turns retries on over a baseline that has them off must still write it.
#[test]
fn each_retry_key_is_written_only_when_it_differs_from_its_default() {
    let defaults = RetrySettings::default();
    let cases = [
        (
            "enabled",
            RetrySettings {
                enabled: !defaults.enabled,
                ..defaults
            },
            (!defaults.enabled).to_string(),
            defaults.enabled.to_string(),
        ),
        (
            "max_retries",
            RetrySettings {
                max_retries: defaults.max_retries + 1,
                ..defaults
            },
            (defaults.max_retries + 1).to_string(),
            defaults.max_retries.to_string(),
        ),
        (
            "base_delay_ms",
            RetrySettings {
                base_delay_ms: defaults.base_delay_ms / 2,
                ..defaults
            },
            (defaults.base_delay_ms / 2).to_string(),
            defaults.base_delay_ms.to_string(),
        ),
        (
            "max_delay_ms",
            RetrySettings {
                max_delay_ms: defaults.max_delay_ms * 2,
                ..defaults
            },
            (defaults.max_delay_ms * 2).to_string(),
            defaults.max_delay_ms.to_string(),
        ),
    ];
    let root = tempfile::tempdir().unwrap();
    let (store, mut saved) = store_with(root.path(), COMMENTED);
    let plain = saved.settings.clone();
    for (key, retry, changed, default) in cases {
        let line = format!("{key} = {changed}");
        let written = Settings {
            retry,
            ..Settings::default()
        }
        .to_toml()
        .unwrap();
        assert_eq!(retry_table(&written), Some(line.clone()), "{written}");

        let mut settings = saved.settings.clone();
        settings.retry = retry;
        let updated = store.update(&saved.stamp, settings).unwrap();
        assert_eq!(updated.settings.retry, retry);
        assert_eq!(
            retry_table(&updated.toml),
            Some(line.clone()),
            "{}",
            updated.toml
        );
        let reset = store
            .set(&updated.stamp, &format!("retry.{key}"), Some(&default))
            .unwrap();
        assert!(reset.settings.retry.is_default());
        assert!(!reset.toml.contains("retry"), "{}", reset.toml);

        let set = store
            .set(&reset.stamp, &format!("retry.{key}"), Some(&changed))
            .unwrap();
        assert_eq!(set.settings.retry, retry);
        assert_eq!(retry_table(&set.toml), Some(line.clone()), "{}", set.toml);
        let mut settings = set.settings.clone();
        settings.retry = defaults;
        let restored = store.update(&set.stamp, settings).unwrap();
        assert!(!restored.toml.contains("retry"), "{}", restored.toml);
        assert_eq!(restored.settings, plain_with_revision(&plain, &restored));
        saved = restored;
    }
}

/// The lines of `document`'s `[retry]` table up to the first line that is
/// not a key, if it has the table.
fn retry_table(document: &str) -> Option<String> {
    let (_, table) = document.split_once("[retry]\n")?;
    Some(
        table
            .lines()
            .take_while(|line| line.contains(" = "))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// `plain` as `saved` stores it: the same settings at the saved revision.
fn plain_with_revision(plain: &Settings, saved: &SettingsSnapshot) -> Settings {
    Settings {
        revision: saved.settings.revision,
        ..plain.clone()
    }
}

#[test]
fn the_pirate_face_fallback_is_on_unless_the_file_turns_it_off() {
    // A file from before the key, and a new one, leave the fallback on and
    // never write the key.
    assert!(Settings::default().pirate_face_fallback);
    let settings = Settings::from_toml(PREFERENCES).unwrap();
    assert!(settings.pirate_face_fallback);
    assert!(!settings.to_toml().unwrap().contains("pirate_face_fallback"));

    // Schema 1 takes the key as an addition, written only when it is off.
    let document = PREFERENCES.replace(
        "revision = 4\n",
        "revision = 4\npirate_face_fallback = false # No BitTorrent.\n",
    );
    let off = Settings::from_toml(&document).unwrap();
    assert!(!off.pirate_face_fallback);
    assert_eq!(off.schema_version, SETTINGS_SCHEMA_VERSION);
    let toml = off.to_toml().unwrap();
    assert!(toml.contains("pirate_face_fallback = false"), "{toml}");
    assert_eq!(Settings::from_toml(&toml).unwrap(), off);

    // Turning it back on keeps the user's other values and comments and
    // removes only the key.
    let root = tempfile::tempdir().unwrap();
    let (store, saved) = store_with(root.path(), &document);
    assert!(!saved.settings.pirate_face_fallback);
    let mut settings = saved.settings.clone();
    settings.pirate_face_fallback = true;
    let restored = store.update(&saved.stamp, settings).unwrap();
    assert!(!restored.toml.contains("pirate_face_fallback"));
    assert!(restored.toml.contains("# Per-model levels."));
    assert!(restored.toml.contains("reserve_tokens = 32768"));
    assert!(restored.settings.pirate_face_fallback);
}

/// `[tools]` joins schema 1 as an addition: absent and default it is never
/// written, `settings set` edits its leaves in place, and a list that names
/// a tool other than a built-in one in `tools.default`, or an unknown key,
/// is refused with the file left as it was.
#[test]
fn the_tools_table_is_an_addition_set_by_leaf_and_checked_before_saving() {
    assert!(Settings::default().tools.is_default());
    let plain = Settings::from_toml(COMMENTED).unwrap();
    assert!(plain.tools.is_default());
    assert!(!plain.to_toml().unwrap().contains("[tools]"));
    let document = format!(
        "{COMMENTED}\n# Tools every chat may use.\n[tools]\ndefault = [\"read\", \"+grep\", \"-read\"]\nexclude = [\"mcp__github__*\"] # No GitHub.\n"
    );
    let settings = Settings::from_toml(&document).unwrap();
    assert_eq!(
        settings.tools.default.as_deref(),
        Some(&["read".to_owned(), "+grep".into(), "-read".into()][..])
    );
    assert_eq!(settings.tools.exclude, ["mcp__github__*"]);
    assert_eq!(settings.tools.default_tools(), ["grep"]);
    assert_eq!(
        Settings::from_toml(&settings.to_toml().unwrap()).unwrap(),
        settings
    );

    let root = tempfile::tempdir().unwrap();
    let (store, saved) = store_with(root.path(), COMMENTED);
    let excluded = store
        .set(&saved.stamp, "tools.exclude", Some(r#"["bash"]"#))
        .unwrap();
    assert_eq!(excluded.settings.tools.exclude, ["bash"]);
    assert!(excluded.toml.contains("[tools]\nexclude = [\"bash\"]\n"));
    assert!(excluded.toml.contains("# End of local settings."));
    let empty_default = store
        .set(&excluded.stamp, "tools.default", Some("[]"))
        .unwrap();
    assert_eq!(empty_default.settings.tools.default, Some(Vec::new()));
    assert!(empty_default.settings.tools.default_tools().is_empty());

    let before = fs::read(settings_file(root.path())).unwrap();
    for value in [r#"["agent_spawn"]"#, r#"["+mcp__x"]"#, r#"["Read"]"#] {
        let error = store
            .set(&empty_default.stamp, "tools.default", Some(value))
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid settings: tools.default names built-in tools (read, bash, edit, write, \
             grep, find, ls); use tools.exclude for other tools",
            "{value}"
        );
    }
    for (value, message) in [
        (
            r#"[" bash"]"#,
            "tools.exclude entries must not start or end with whitespace",
        ),
        (
            r#"[""]"#,
            "tools.exclude entries must be nonempty single lines of at most 256 bytes",
        ),
    ] {
        let error = store
            .set(&empty_default.stamp, "tools.exclude", Some(value))
            .unwrap_err();
        assert_eq!(error.to_string(), format!("invalid settings: {message}"));
    }
    let unknown = format!("{}allow = [\"read\"]\n", empty_default.toml);
    let error = store
        .update_document(&empty_default.stamp, &unknown)
        .unwrap_err();
    assert!(
        matches!(&error, SettingsError::UnknownSetting(key) if key == "allow"),
        "{error}"
    );
    assert_eq!(fs::read(settings_file(root.path())).unwrap(), before);

    // Unsetting both keys keeps the table's header, and any comment on it,
    // as for the other tables, and the defaults apply.
    let commented = store
        .update_document(
            &empty_default.stamp,
            &empty_default
                .toml
                .replace("[tools]\n", "# Tools every chat may use.\n[tools]\n"),
        )
        .unwrap();
    let cleared = store.set(&commented.stamp, "tools.default", None).unwrap();
    let cleared = store.set(&cleared.stamp, "tools.exclude", None).unwrap();
    assert!(cleared.settings.tools.is_default());
    assert!(
        cleared
            .toml
            .contains("# Tools every chat may use.\n[tools]\n"),
        "{}",
        cleared.toml
    );
    assert!(!cleared.toml.contains("exclude"));
    assert!(cleared.toml.contains("# End of local settings."));

    // Without a comment, unsetting the last key removes the header too, as
    // a build before `[tools]` refuses even an empty one, and a later whole
    // save does not bring it back.
    let excluded = store
        .set(&cleared.stamp, "tools.exclude", Some(r#"["bash"]"#))
        .unwrap();
    let bare = store
        .update_document(
            &excluded.stamp,
            &excluded
                .toml
                .replace("# Tools every chat may use.\n[tools]\n", "[tools]\n"),
        )
        .unwrap();
    assert!(bare.toml.contains("[tools]\nexclude"), "{}", bare.toml);
    let unset = store.set(&bare.stamp, "tools.exclude", None).unwrap();
    assert!(!unset.toml.contains("[tools]"), "{}", unset.toml);
    assert!(unset.toml.contains("# End of local settings."));
    let mut settings = unset.settings.clone();
    settings.external_editor = Some("vi".into());
    let saved = store.update(&unset.stamp, settings).unwrap();
    assert!(!saved.toml.contains("[tools]"), "{}", saved.toml);
    // A whole save that leaves an empty, uncommented `[tools]` drops it.
    let empty = store
        .update_document(
            &saved.stamp,
            &saved.toml.replace(
                "# End of local settings.",
                "[tools]\n\n# End of local settings.",
            ),
        )
        .unwrap();
    assert!(empty.toml.contains("[tools]"));
    let mut settings = empty.settings.clone();
    settings.external_editor = Some("nano".into());
    let saved = store.update(&empty.stamp, settings).unwrap();
    assert!(!saved.toml.contains("[tools]"), "{}", saved.toml);
}

#[test]
fn documents_up_to_eight_mebibytes_are_accepted() {
    assert_eq!(MAX_SETTINGS_BYTES, 8 * 1024 * 1024);
    let root = tempfile::tempdir().unwrap();
    let (store, saved) = store_with(root.path(), COMMENTED);
    let padding = MAX_SETTINGS_BYTES - COMMENTED.len() - "#\n".len();
    let largest = format!("{COMMENTED}#{}\n", "x".repeat(padding));
    assert_eq!(largest.len(), MAX_SETTINGS_BYTES);
    assert!(Settings::from_toml(&largest).is_ok());
    let stored = store.update_document(&saved.stamp, &largest).unwrap();
    assert_eq!(stored.toml.len(), MAX_SETTINGS_BYTES);
    assert_eq!(store.load().unwrap().stamp, stored.stamp);

    let oversized = format!("{largest}#");
    assert!(matches!(
        Settings::from_toml(&oversized),
        Err(SettingsError::Invalid(_))
    ));
    assert!(matches!(
        store.update_document(&stored.stamp, &oversized),
        Err(SettingsError::Invalid(_))
    ));
    assert_eq!(
        fs::read_to_string(settings_file(root.path())).unwrap(),
        stored.toml
    );
}

#[test]
fn applied_records_keep_their_own_format_version() {
    assert_eq!(APPLIED_RECORD_VERSION, 1);
    let root = tempfile::tempdir().unwrap();
    let (store, saved) = store_with(root.path(), PREFERENCES);
    let state = root.path().join("state");
    fs::DirBuilder::new().mode(0o700).create(&state).unwrap();
    let state = fs::canonicalize(state).unwrap();
    let config = fs::canonicalize(root.path().join("config")).unwrap();
    let daemon = DaemonIdentity {
        instance_id: CommandId::new(),
        pid: std::process::id(),
        state_dir: state.clone(),
        config_dir: config,
        executable: std::env::current_exe().unwrap(),
        service_id: None,
    };
    let applied = store
        .record_applied(&state, Some(&saved), &saved.settings, &daemon, 9)
        .unwrap();
    assert_eq!(applied.schema_version, APPLIED_RECORD_VERSION);
    let path = state.join("applied-settings.json");
    let written: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(written["schema_version"], 1);
    assert_eq!(store.load_applied(&state).unwrap(), Some(applied.clone()));

    // A record format this build does not know is refused and preserved.
    let mut newer = written.clone();
    newer["schema_version"] = 2.into();
    let bytes = serde_json::to_vec(&newer).unwrap();
    fs::write(&path, &bytes).unwrap();
    assert!(store.load_applied(&state).is_err());
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

#[test]
fn an_external_endpoint_can_name_the_llama_cpp_wire_format() {
    use quip_runtime::{ExecutionSettings, ExternalProtocol};
    let base = "schema_version = 1\nrevision = 0\n\n[execution]\nmode = \"external_qwen\"\nendpoint = \"http://127.0.0.1:8090/v1/chat/completions\"\nmodel = \"m\"\n";
    let plain = Settings::from_toml(base).unwrap();
    let ExecutionSettings::ExternalQwen(external) = &plain.execution else {
        panic!("external settings");
    };
    assert_eq!(external.protocol, ExternalProtocol::OpenAi);
    // The default is never written, so older binaries still read the file.
    assert!(!plain.to_toml().unwrap().contains("protocol"));
    let llama = Settings::from_toml(&format!("{base}protocol = \"llama_cpp\"\n")).unwrap();
    let ExecutionSettings::ExternalQwen(external) = &llama.execution else {
        panic!("external settings");
    };
    assert_eq!(external.protocol, ExternalProtocol::LlamaCpp);
    assert!(
        llama
            .to_toml()
            .unwrap()
            .contains("protocol = \"llama_cpp\"")
    );
    assert!(Settings::from_toml(&format!("{base}protocol = \"grpc\"\n")).is_err());
}
