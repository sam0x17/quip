//! Parity with upstream 1.8.0, checked against `tests/fixtures/reference-theme.json`, which
//! `tests/fixtures/reference-theme.mjs` captures from the upstream theme code.

use super::{
    Appearance, BUILTINS, builtin,
    color::{self, ColorValue},
    file, setting,
    tokens::{Slot, TOKENS},
};
use crate::palette;
use ratatui::style::Color;
use serde_json::Value;
use std::sync::OnceLock;

fn oracle() -> &'static Value {
    static ORACLE: OnceLock<Value> = OnceLock::new();
    ORACLE.get_or_init(|| {
        serde_json::from_str(include_str!("../../tests/fixtures/reference-theme.json")).unwrap()
    })
}

fn appearance(value: &Value) -> Option<Appearance> {
    match value.as_str() {
        Some("dark") => Some(Appearance::Dark),
        Some("light") => Some(Appearance::Light),
        None if value.is_null() => None,
        _ => panic!("unexpected appearance {value}"),
    }
}

/// An oracle color as upstream emitted it: a palette index, `default`, or `#rrggbb`.
fn emitted(value: &Value) -> Color {
    if let Some(index) = value.as_u64() {
        return Color::Indexed(index as u8);
    }
    let text = value.as_str().unwrap();
    if text == "default" {
        return Color::Reset;
    }
    let channel = |range| u8::from_str_radix(&text[range], 16).unwrap();
    Color::Rgb(channel(1..3), channel(3..5), channel(5..7))
}

fn assert_tokens(label: &str, theme: &file::ResolvedTheme, expected: &Value) {
    let expected = expected.as_object().unwrap();
    assert_eq!(expected.len(), TOKENS.len(), "{label}");
    for (index, token) in TOKENS.iter().enumerate() {
        let [indexed, truecolor] = expected[token.name].as_array().unwrap().as_slice() else {
            panic!("{label}: malformed oracle row for {}", token.name);
        };
        let color = theme.color(index);
        assert_eq!(
            color.terminal(false),
            emitted(indexed),
            "{label} {}",
            token.name
        );
        assert_eq!(
            color.terminal(true),
            emitted(truecolor),
            "{label} {}",
            token.name
        );
    }
}

/// The upstream `getThemeExportColors`, where an unset color is absent.
fn assert_export(label: &str, export: &file::ExportColors, expected: &Value) {
    let expected = expected
        .as_object()
        .unwrap_or_else(|| panic!("{label}: no export colors in the oracle"));
    for (actual, key) in [
        (&export.page_bg, "pageBg"),
        (&export.card_bg, "cardBg"),
        (&export.info_bg, "infoBg"),
    ] {
        assert_eq!(
            actual.as_deref(),
            expected.get(key).map(|value| value.as_str().unwrap()),
            "{label} export {key}"
        );
    }
}

#[test]
fn oracle_holds_every_documented_case() {
    // The counts in docs/development.md; a truncated recapture fails here.
    let count = |key: &str| oracle()[key].as_array().unwrap().len();
    assert_eq!(count("tokens"), 56);
    assert_eq!(count("colors"), 90);
    assert_eq!(count("documents"), 101);
    assert_eq!(count("settings"), 21);
    assert_eq!(count("colorfgbg"), 28);
    assert_eq!(count("terminal"), 32);
    let documents = oracle()["documents"].as_array().unwrap();
    let loaded = documents.iter().filter(|case| case.get("ok").is_some());
    assert_eq!(loaded.clone().count(), 33);
    let exported = loaded.filter(|case| {
        case["ok"]["export"]
            .as_object()
            .is_some_and(|export| !export.is_empty())
    });
    assert_eq!(exported.count(), 5);
}

#[test]
fn oracle_was_captured_from_upstream_1_8_0() {
    let oracle = oracle();
    assert_eq!(oracle["oracle_version"], "1.8.0");
    for path in [
        "dist/modes/interactive/theme/theme.js",
        "dist/modes/interactive/theme/theme-schema.js",
        "dist/modes/interactive/theme/theme-tokens.js",
        "node_modules/@earendil-works/<name>-tui/dist/colors.js",
        "node_modules/@earendil-works/<name>-tui/dist/oklab.js",
    ] {
        assert!(oracle["sources"][path].is_string(), "{path}");
    }
    let readme = include_str!("builtin/README");
    for (name, source) in BUILTINS {
        assert_eq!(
            source, oracle["builtins"][name]["source"],
            "builtin/{name}.json differs from the file upstream loaded"
        );
        let hash = oracle["sources"][format!("dist/modes/interactive/theme/{name}.json")]
            .as_str()
            .unwrap();
        assert!(
            readme.contains(hash),
            "{name}.json hash is missing from builtin/README"
        );
    }
}

#[test]
fn tokens_match_upstream() {
    let expected = oracle()["tokens"].as_array().unwrap();
    assert_eq!(expected.len(), TOKENS.len());
    for (token, expected) in TOKENS.iter().zip(expected) {
        assert_eq!(expected["name"], token.name);
        let slot = match token.slot {
            Slot::Foreground => "foreground",
            Slot::Background => "background",
        };
        assert_eq!(expected["slot"], slot, "{}", token.name);
        assert_eq!(
            expected["fallback"].as_str(),
            token.fallback,
            "{}",
            token.name
        );
        assert_eq!(expected["description"], token.description, "{}", token.name);
    }
}

#[test]
fn colors_match_upstream_in_hex_and_both_color_modes() {
    for case in oracle()["colors"].as_array().unwrap() {
        let value = &case["value"];
        let parsed = match value {
            Value::Number(number) => color::indexed(number.as_f64().unwrap()),
            Value::String(text) => color::parse(text),
            _ => panic!("unexpected color case {value}"),
        };
        if let Some(error) = case["error"].as_str() {
            assert_eq!(parsed.unwrap_err(), error, "{value}");
            continue;
        }
        let parsed = parsed.unwrap_or_else(|error| panic!("{value}: {error}"));
        assert_eq!(parsed.hex().as_deref(), case["hex"].as_str(), "{value}");
        assert_eq!(parsed.terminal(false), emitted(&case["ansi256"]), "{value}");
        assert_eq!(
            parsed.terminal(true),
            emitted(&case["truecolor"]),
            "{value}"
        );
        let lightness = case["lightness"].as_f64().unwrap();
        assert!(
            (parsed.lightness().unwrap() - lightness).abs() < 1e-12,
            "{value}: lightness {:?} != {lightness}",
            parsed.lightness()
        );
    }
}

#[test]
fn builtins_match_upstream() {
    for (name, _) in BUILTINS {
        let expected = &oracle()["builtins"][name];
        let theme = builtin(name).unwrap();
        assert_eq!(theme.name, name);
        assert_eq!(theme.name, expected["name"]);
        assert_eq!(
            theme.appearance,
            appearance(&expected["appearance"]),
            "{name}"
        );
        assert_tokens(name, &theme, &expected["tokens"]);
        for (index, token) in TOKENS.iter().enumerate() {
            assert_eq!(
                theme.color(index).hex().as_deref(),
                expected["hex"][token.name].as_str(),
                "{name} {}",
                token.name
            );
        }
        assert_export(name, theme.export(), &expected["export"]);
    }
    assert_eq!(builtin("system"), None);
}

#[test]
fn theme_documents_load_or_fail_as_upstream_does() {
    for case in oracle()["documents"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let source = case["source"].as_str().unwrap();
        let result = file::parse(label, source.as_bytes());
        if label.starts_with("quip-parse-") {
            // A deliberate difference (docs/development.md): serde_json refuses JSON that upstream
            // loads, or rejects with a schema error.
            let actual = result.unwrap_err();
            let prefix = format!("Failed to parse theme {label}: ");
            assert!(actual.starts_with(&prefix), "{label}: {actual}");
            assert!(
                case["error"]
                    .as_str()
                    .is_none_or(|error| !error.starts_with(&prefix)),
                "{label}: upstream also fails to parse it"
            );
            continue;
        }
        if let Some(error) = case["error"].as_str() {
            let actual = result.unwrap_err();
            if label.starts_with("parse-") {
                // The text after the upstream prefix is V8's, which Quip does not reproduce.
                let prefix = format!("Failed to parse theme {label}: ");
                assert!(error.starts_with(&prefix), "{label}: {error}");
                assert!(actual.starts_with(&prefix), "{label}: {actual}");
            } else {
                assert_eq!(actual, error, "{label}");
            }
            continue;
        }
        let theme = result.unwrap_or_else(|error| panic!("{label}: {error}"));
        let expected = &case["ok"];
        assert_eq!(theme.name, expected["name"], "{label}");
        assert_eq!(
            theme.appearance,
            appearance(&expected["appearance"]),
            "{label}"
        );
        assert_tokens(label, &theme, &expected["tokens"]);
        assert_export(label, theme.export(), &expected["export"]);
    }
}

#[test]
fn theme_settings_resolve_as_upstream_does() {
    for case in oracle()["settings"].as_array().unwrap() {
        let value = case["value"].as_str().unwrap();
        let auto = setting::parse_auto(value);
        assert_eq!(
            auto,
            case["auto"].as_object().map(|auto| (
                auto["lightTheme"].as_str().unwrap(),
                auto["darkTheme"].as_str().unwrap()
            )),
            "{value:?}"
        );
        for (terminal, key) in [(Appearance::Light, "light"), (Appearance::Dark, "dark")] {
            assert_eq!(
                setting::resolve(value, terminal),
                case[key].as_str(),
                "{value:?} on a {key} terminal"
            );
        }
    }
    for case in oracle()["colorfgbg"].as_array().unwrap() {
        let value = case["value"].as_str();
        assert_eq!(
            setting::colorfgbg(value),
            appearance(&case["appearance"]),
            "COLORFGBG={value:?}"
        );
    }
}

#[test]
fn terminal_appearance_follows_upstream() {
    for case in oracle()["terminal"].as_array().unwrap() {
        let color = |key: &str| {
            let hex = case[key].as_str()?;
            let channel = |range| u8::from_str_radix(&hex[range], 16).unwrap();
            Some([channel(1..3), channel(3..5), channel(5..7)])
        };
        let reports = palette::fixtures::reports(color("foreground"), color("background"));
        assert_eq!(
            Some(palette::detect_appearance(
                &reports,
                case["colorfgbg"].as_str()
            )),
            appearance(&case["appearance"]),
            "{case}"
        );
    }
}

#[test]
fn file_themes_render_without_dim_text() {
    // Only the generated system theme renders faint text; file themes carry plain colors.
    let theme = builtin("dark").unwrap();
    for style in theme.style_table(true).iter().skip(1) {
        assert!(style.add_modifier.is_empty());
        assert!(style.fg.is_some() ^ style.bg.is_some());
    }
    assert_ne!(theme.color(0), ColorValue::Default);
}
