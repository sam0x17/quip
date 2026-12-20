use quip_types::*;
use serde_json::{Value, json};

fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, String> {
    serde_json::from_value(value).map_err(|error| error.to_string())
}

#[test]
fn default_tables_serialize_empty_and_missing_keys_take_defaults() {
    assert_eq!(
        serde_json::to_value(ContextPreferences::default()).unwrap(),
        json!({})
    );
    assert_eq!(
        serde_json::to_value(ThinkingPreferences::default()).unwrap(),
        json!({})
    );
    assert_eq!(
        serde_json::to_value(GoalPreferences::default()).unwrap(),
        json!({})
    );
    assert_eq!(
        serde_json::to_value(UiPreferences::default()).unwrap(),
        json!({})
    );
    assert_eq!(
        serde_json::to_value(ImagePreferences::default()).unwrap(),
        json!({})
    );
    let context: ContextPreferences = decode(json!({})).unwrap();
    assert!(context.auto_compaction && context.is_default());
    let goals: GoalPreferences = decode(json!({})).unwrap();
    assert!(goals.resume_after_restart);
    let ui: UiPreferences = decode(json!({"editor_padding_x": 2})).unwrap();
    assert_eq!(ui.autocomplete_max_visible, 5);
    assert_eq!(ui.tui_mode, TuiMode::Fullscreen);
    assert!(ui.skill_commands && ui.copy_on_select);
    let images: ImagePreferences = decode(json!({"block_images": true})).unwrap();
    assert!(images.auto_resize && images.block_images);
}

#[test]
fn non_default_values_round_trip_with_their_spellings() {
    let ui = UiPreferences {
        tui_mode: TuiMode::Regular,
        double_escape_action: DoubleEscapeAction::None,
        tree_filter_mode: TreeFilterMode::LabeledOnly,
        quiet_startup: QuietStartup::Header,
        editor_padding_x: 3,
        autocomplete_max_visible: 20,
        skill_commands: false,
        copy_on_select: false,
        terminal: TerminalPreferences {
            show_images: false,
            image_width_cells: 120,
            images: ImageProtocolPreference::Iterm2,
            hyperlinks: AutoBool::Off,
            true_color: AutoBool::On,
        },
    };
    let value = serde_json::to_value(ui).unwrap();
    assert_eq!(
        value,
        json!({
            "tui_mode": "regular",
            "double_escape_action": "none",
            "tree_filter_mode": "labeled-only",
            "quiet_startup": "header",
            "editor_padding_x": 3,
            "autocomplete_max_visible": 20,
            "skill_commands": false,
            "copy_on_select": false,
            "terminal": {
                "show_images": false,
                "image_width_cells": 120,
                "images": "iterm2",
                "hyperlinks": false,
                "true_color": true,
            },
        })
    );
    assert_eq!(decode::<UiPreferences>(value).unwrap(), ui);
    for (mode, text) in [
        (TreeFilterMode::Default, "default"),
        (TreeFilterMode::NoTools, "no-tools"),
        (TreeFilterMode::UserOnly, "user-only"),
        (TreeFilterMode::LabeledOnly, "labeled-only"),
        (TreeFilterMode::All, "all"),
    ] {
        assert_eq!(serde_json::to_value(mode).unwrap(), json!(text));
    }
    for (action, text) in [
        (DoubleEscapeAction::Tree, "tree"),
        (DoubleEscapeAction::Fork, "fork"),
        (DoubleEscapeAction::None, "none"),
    ] {
        assert_eq!(serde_json::to_value(action).unwrap(), json!(text));
    }

    let context = ContextPreferences {
        auto_compaction: false,
        reserve_tokens: Some(32_768),
        keep_recent_tokens: Some(8_192),
        reconstruction_tokens: None,
        recent_tool_tokens: None,
    };
    let value = serde_json::to_value(context).unwrap();
    assert_eq!(
        value,
        json!({"auto_compaction": false, "reserve_tokens": 32768, "keep_recent_tokens": 8192})
    );
    assert_eq!(decode::<ContextPreferences>(value).unwrap(), context);
    let configured = ContextPreferences {
        reconstruction_tokens: Some(16_384),
        recent_tool_tokens: Some(5_000),
        ..context
    };
    let value = serde_json::to_value(configured).unwrap();
    assert_eq!(value["reconstruction_tokens"], 16_384);
    assert_eq!(value["recent_tool_tokens"], 5_000);
    assert_eq!(decode::<ContextPreferences>(value).unwrap(), configured);

    let thinking = ThinkingPreferences {
        default: Some(ThinkingLevel::Xhigh),
        models: [("local-qwen4".to_owned(), "low".to_owned())].into(),
    };
    let value = serde_json::to_value(&thinking).unwrap();
    assert_eq!(
        value,
        json!({"default": "xhigh", "models": {"local-qwen4": "low"}})
    );
    assert_eq!(decode::<ThinkingPreferences>(value).unwrap(), thinking);
}

/// The saved default takes any of the seven thinking levels. Quip's four levels are
/// written exactly as `ReasoningLevel` writes them, so files saved before
/// the default took all seven levels load unchanged and an older build reads a
/// file that uses only those four.
#[test]
fn the_default_level_takes_all_seven_spellings_and_keeps_quip_spellings() {
    for level in ThinkingLevel::ALL {
        let value = json!({"default": level.as_str()});
        let thinking: ThinkingPreferences = decode(value.clone()).unwrap();
        assert_eq!(thinking.default, Some(level));
        assert_eq!(serde_json::to_value(&thinking).unwrap(), value);
    }
    for level in [
        ReasoningLevel::Off,
        ReasoningLevel::Low,
        ReasoningLevel::High,
        ReasoningLevel::Xhigh,
    ] {
        assert_eq!(
            serde_json::to_string(&ThinkingLevel::from(level)).unwrap(),
            serde_json::to_string(&level).unwrap()
        );
    }
    for invalid in ["High", "MEDIUM", "none", "extra-high", ""] {
        assert!(
            decode::<ThinkingPreferences>(json!({ "default": invalid })).is_err(),
            "{invalid}"
        );
    }
}

#[test]
fn quiet_startup_accepts_only_booleans_and_header() {
    for (value, expected) in [
        (json!(false), QuietStartup::Off),
        (json!("header"), QuietStartup::Header),
        (json!(true), QuietStartup::On),
    ] {
        assert_eq!(decode::<QuietStartup>(value.clone()).unwrap(), expected);
        assert_eq!(serde_json::to_value(expected).unwrap(), value);
    }
    for invalid in [json!("on"), json!("true"), json!(1), json!(null)] {
        assert!(decode::<QuietStartup>(invalid).is_err());
    }
}

#[test]
fn terminal_overrides_take_auto_or_their_values() {
    for (value, expected) in [
        (json!("auto"), AutoBool::Auto),
        (json!(true), AutoBool::On),
        (json!(false), AutoBool::Off),
    ] {
        assert_eq!(decode::<AutoBool>(value.clone()).unwrap(), expected);
        assert_eq!(serde_json::to_value(expected).unwrap(), value);
    }
    assert_eq!(AutoBool::Auto.value(), None);
    assert_eq!(AutoBool::On.value(), Some(true));
    assert_eq!(AutoBool::Off.value(), Some(false));
    for invalid in [
        json!("on"),
        json!("true"),
        json!("Auto"),
        json!(1),
        json!(null),
    ] {
        assert!(decode::<AutoBool>(invalid.clone()).is_err(), "{invalid}");
    }

    for (value, expected) in [
        (json!("auto"), ImageProtocolPreference::Auto),
        (json!("kitty"), ImageProtocolPreference::Kitty),
        (json!("iterm2"), ImageProtocolPreference::Iterm2),
        (json!(false), ImageProtocolPreference::Off),
    ] {
        assert_eq!(
            decode::<ImageProtocolPreference>(value.clone()).unwrap(),
            expected
        );
        assert_eq!(serde_json::to_value(expected).unwrap(), value);
    }
    for invalid in [
        json!(true),
        json!("none"),
        json!("Kitty"),
        json!("sixel"),
        json!(0),
    ] {
        assert!(
            decode::<ImageProtocolPreference>(invalid.clone()).is_err(),
            "{invalid}"
        );
    }

    // A table that sets only some keys takes the defaults for the rest, and
    // defaults are never written.
    let terminal: TerminalPreferences = decode(json!({"hyperlinks": true})).unwrap();
    assert_eq!(
        terminal,
        TerminalPreferences {
            hyperlinks: AutoBool::On,
            ..TerminalPreferences::default()
        }
    );
    assert!(terminal.show_images);
    assert_eq!(terminal.image_width_cells, 60);
    assert_eq!(terminal.images, ImageProtocolPreference::Auto);
    assert_eq!(
        serde_json::to_value(terminal).unwrap(),
        json!({"hyperlinks": true})
    );
    assert_eq!(
        serde_json::to_value(TerminalPreferences::default()).unwrap(),
        json!({})
    );
    let ui: UiPreferences = decode(json!({"terminal": {"true_color": false}})).unwrap();
    assert_eq!(ui.terminal.true_color, AutoBool::Off);
    assert_eq!(
        serde_json::to_value(ui).unwrap(),
        json!({"terminal": {"true_color": false}})
    );
    assert!(decode::<TerminalPreferences>(json!({"clear_on_shrink": true})).is_err());
}

#[test]
fn each_table_rejects_unknown_keys() {
    let unknown = json!({"theme": "dark"});
    assert!(decode::<ContextPreferences>(unknown.clone()).is_err());
    assert!(decode::<ThinkingPreferences>(unknown.clone()).is_err());
    assert!(decode::<GoalPreferences>(unknown.clone()).is_err());
    // The theme belongs to [appearance], not [ui].
    assert!(decode::<UiPreferences>(unknown.clone()).is_err());
    assert!(decode::<ImagePreferences>(unknown).is_err());
    assert!(decode::<UiPreferences>(json!({"tui_mode": "Regular"})).is_err());
    // A switch takes a boolean only.
    assert!(decode::<UiPreferences>(json!({"skill_commands": "false"})).is_err());
    assert!(decode::<UiPreferences>(json!({"copy_on_select": 0})).is_err());
    assert!(decode::<ThinkingPreferences>(json!({"default": "medium"})).is_ok());
    assert!(decode::<ThinkingPreferences>(json!({"default": "private-level"})).is_err());
}

#[test]
fn validation_bounds_each_value_without_quoting_it() {
    let mut ui = UiPreferences::default();
    assert!(ui.validate().is_ok());
    ui.editor_padding_x = 4;
    assert!(ui.validate().is_err());
    ui.editor_padding_x = 3;
    for (rows, valid) in [(2, false), (3, true), (20, true), (21, false)] {
        ui.autocomplete_max_visible = rows;
        assert_eq!(ui.validate().is_ok(), valid, "{rows}");
    }
    ui.autocomplete_max_visible = 20;
    for (cells, valid) in [(0, false), (1, true), (512, true), (513, false)] {
        ui.terminal.image_width_cells = cells;
        assert_eq!(ui.validate().is_ok(), valid, "{cells}");
        assert_eq!(ui.terminal.validate().is_ok(), valid, "{cells}");
    }

    for (tokens, valid) in [
        (0, false),
        (1, true),
        (MAX_CONTEXT_OVERRIDE_TOKENS, true),
        (MAX_CONTEXT_OVERRIDE_TOKENS + 1, false),
    ] {
        let reserve = ContextPreferences {
            reserve_tokens: Some(tokens),
            ..ContextPreferences::default()
        };
        let recent = ContextPreferences {
            keep_recent_tokens: Some(tokens),
            ..ContextPreferences::default()
        };
        let reconstruction = ContextPreferences {
            reconstruction_tokens: Some(tokens),
            ..ContextPreferences::default()
        };
        let recent_tools = ContextPreferences {
            recent_tool_tokens: Some(tokens),
            ..ContextPreferences::default()
        };
        assert_eq!(reserve.validate().is_ok(), valid, "{tokens}");
        assert_eq!(recent.validate().is_ok(), valid, "{tokens}");
        assert_eq!(reconstruction.validate().is_ok(), valid, "{tokens}");
        assert_eq!(recent_tools.validate().is_ok(), valid, "{tokens}");
    }

    let thinking = |model: &str, level: &str| ThinkingPreferences {
        default: None,
        models: [(model.to_owned(), level.to_owned())].into(),
    };
    assert!(thinking("qwen3.5 [1m]", "medium").validate().is_ok());
    assert!(thinking("claude-opus-5-5", "max").validate().is_ok());
    for (model, level) in [
        ("", "low"),
        (" padded", "low"),
        ("bell\u{7}", "low"),
        ("model", ""),
        ("model", "High"),
        ("private-model-name", "a private value"),
    ] {
        let error = thinking(model, level).validate().unwrap_err();
        assert!(!error.contains("private"), "{error}");
    }
    assert!(
        thinking(&"m".repeat(MAX_THINKING_MODEL_ID_BYTES), "low")
            .validate()
            .is_ok()
    );
    assert!(
        thinking(&"m".repeat(MAX_THINKING_MODEL_ID_BYTES + 1), "low")
            .validate()
            .is_err()
    );
    let crowded = ThinkingPreferences {
        default: None,
        models: (0..=MAX_THINKING_MODEL_OVERRIDES)
            .map(|index| (format!("model-{index}"), "low".to_owned()))
            .collect(),
    };
    assert!(crowded.validate().is_err());
}

#[test]
fn settings_revisions_round_trip() {
    let revision = SettingsRevision {
        revision: 7,
        digest: "a".repeat(64),
    };
    let value = serde_json::to_value(&revision).unwrap();
    assert_eq!(value, json!({"revision": 7, "digest": "a".repeat(64)}));
    assert_eq!(decode::<SettingsRevision>(value).unwrap(), revision);
}

/// A custom prompt over the limit is refused by its exact size, in bytes,
/// never truncated or quoted; a reader that stopped counting says so.
#[test]
fn an_oversized_custom_prompt_is_named_by_its_size() {
    let limit = MAX_SYSTEM_PROMPT_BYTES;
    assert_eq!(limit, 1_048_576);
    assert_eq!(PromptTooLarge::check(&"é".repeat(limit / 2)), Ok(()));
    let over = format!("{}x", "é".repeat(limit / 2));
    let error = PromptTooLarge::check(&over).unwrap_err();
    assert_eq!(
        error,
        PromptTooLarge {
            bytes: limit + 1,
            more: false
        }
    );
    assert_eq!(
        error.to_string(),
        "The custom prompt is 1,048,577 bytes; the limit is 1,048,576 bytes (1 MiB)."
    );
    let counted = PromptTooLarge {
        bytes: 8 * 1024 * 1024,
        more: true,
    };
    assert_eq!(
        counted.to_string(),
        "The custom prompt is more than 8,388,608 bytes; the limit is 1,048,576 bytes (1 MiB)."
    );
}
