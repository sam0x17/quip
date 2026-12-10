//! Parity with Pi 1.8.0, checked against `tests/fixtures/pi-theme.json`, which
//! `tests/fixtures/pi-theme.mjs` captures from Pi's own theme code.

use super::{Appearance, color, setting};
use ratatui::style::Color;
use serde_json::Value;
use std::sync::OnceLock;

fn oracle() -> &'static Value {
    static ORACLE: OnceLock<Value> = OnceLock::new();
    ORACLE.get_or_init(|| {
        serde_json::from_str(include_str!("../../tests/fixtures/pi-theme.json")).unwrap()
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

/// An oracle color as Pi emitted it: a palette index, `default`, or `#rrggbb`.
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

#[test]
fn oracle_was_captured_from_pi_1_8_0() {
    let oracle = oracle();
    assert_eq!(oracle["pi_version"], "1.8.0");
    for path in [
        "dist/modes/interactive/theme/theme.js",
        "dist/modes/interactive/theme/theme-schema.js",
        "dist/modes/interactive/theme/theme-tokens.js",
        "node_modules/@earendil-works/pi-tui/dist/colors.js",
        "node_modules/@earendil-works/pi-tui/dist/oklab.js",
    ] {
        assert!(oracle["sources"][path].is_string(), "{path}");
    }
}

#[test]
fn colors_match_pi_in_hex_and_both_color_modes() {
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
fn theme_settings_resolve_as_pi_does() {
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
