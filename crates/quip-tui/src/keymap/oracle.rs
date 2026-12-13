//! Parity with upstream 1.8.0, checked against `tests/fixtures/reference-keys.json`, which
//! `tests/fixtures/reference-keys.mjs` captures from the upstream keybinding code.

use super::{
    Action, KeyId, Keymap, Platform,
    actions::{LEGACY_NAMES, UPSTREAM_ACTIONS},
    file::{self, Format},
    key::format_key_text,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::Value;
use std::{collections::BTreeSet, sync::OnceLock};

fn oracle() -> &'static Value {
    static ORACLE: OnceLock<Value> = OnceLock::new();
    ORACLE.get_or_init(|| {
        serde_json::from_str(include_str!("../../tests/fixtures/reference-keys.json")).unwrap()
    })
}

fn array(value: &Value) -> &Vec<Value> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("expected an array, found {value}"))
}

fn strings(value: &Value) -> Vec<&str> {
    array(value)
        .iter()
        .map(|key| key.as_str().unwrap())
        .collect()
}

/// The platforms the oracle was captured on.
fn platforms() -> [(&'static str, Platform); 3] {
    [
        ("linux", Platform::default()),
        (
            "darwin",
            Platform {
                darwin: true,
                ..Platform::default()
            },
        ),
        (
            "wsl",
            Platform {
                wsl: true,
                ..Platform::default()
            },
        ),
    ]
}

#[test]
fn oracle_holds_every_documented_case() {
    // The counts in docs/development.md; a truncated recapture fails here.
    let oracle = oracle();
    for (platform, _) in platforms() {
        assert_eq!(
            array(&oracle["keybindings"][platform]).len(),
            UPSTREAM_ACTIONS
        );
        assert_eq!(array(&oracle["files"][platform]).len(), 28, "{platform}");
    }
    assert_eq!(array(&oracle["migrations"]).len(), 59);
    assert_eq!(array(&oracle["grammar"]).len(), 121);
    for platform in ["linux", "darwin"] {
        assert_eq!(array(&oracle["keytext"][platform]).len(), 40);
        assert!(oracle["hotkeys"][platform]["defaults"].is_string());
        assert!(oracle["hotkeys"][platform]["fixture"].is_string());
    }
    assert_eq!(array(&oracle["legacy"]["keys"]).len(), 84);
    assert_eq!(array(&oracle["legacy"]["rows"]).len(), 36);
}

#[test]
fn oracle_was_captured_from_upstream_1_8_0() {
    let oracle = oracle();
    assert_eq!(oracle["oracle_version"], "1.8.0");
    for path in [
        "dist/core/keybindings.js",
        "dist/core/key-id-schema.js",
        "dist/modes/interactive/components/keybinding-hints.js",
        "dist/modes/interactive/interactive-mode.js",
        "dist/utils/wsl.js",
        "node_modules/@earendil-works/<name>-tui/dist/keybindings.js",
        "node_modules/@earendil-works/<name>-tui/dist/keys.js",
    ] {
        assert!(oracle["sources"][path].is_string(), "{path}");
    }
}

#[test]
fn actions_match_upstream_on_every_platform() {
    for (name, platform) in platforms() {
        let expected = array(&oracle()["keybindings"][name]);
        let keymap = Keymap::defaults(platform);
        for (action, expected) in Action::ALL.iter().zip(expected) {
            let info = action.info();
            assert_eq!(expected["id"], info.id, "{name}");
            assert_eq!(
                expected["description"], info.description,
                "{name} {}",
                info.id
            );
            assert_eq!(
                strings(&expected["defaults"]),
                action.default_keys(platform),
                "{name} {}",
                info.id
            );
            assert_eq!(expected["text"], keymap.text(*action), "{name} {}", info.id);
            assert_eq!(
                expected["display"],
                keymap.display(*action),
                "{name} {}",
                info.id
            );
        }
        // Quip's own actions follow the upstream ones and use IDs upstream does not have.
        for action in &Action::ALL[UPSTREAM_ACTIONS..] {
            assert!(
                expected
                    .iter()
                    .all(|upstream| upstream["id"] != action.id()),
                "{}",
                action.id()
            );
            assert!(!action.is_upstream());
        }
    }
}

#[test]
fn legacy_names_match_upstream() {
    let expected = array(&oracle()["migrations"]);
    assert_eq!(expected.len(), LEGACY_NAMES.len());
    for ((name, action), expected) in LEGACY_NAMES.iter().zip(expected) {
        assert_eq!(expected[0], *name);
        assert_eq!(expected[1], action.id(), "{name}");
    }
}

#[test]
fn key_grammar_matches_upstream() {
    for case in array(&oracle()["grammar"]) {
        let Some(text) = case["value"].as_str() else {
            continue;
        };
        assert_eq!(
            KeyId::parse(text).is_ok(),
            case["accepted"].as_bool().unwrap(),
            "{text:?}"
        );
    }
}

#[test]
fn key_values_in_files_match_upstream() {
    // Values that are not strings only arise in files: upstream drops the entry unless it is a key
    // or a list of keys that all follow the grammar.
    for case in array(&oracle()["grammar"]) {
        let document = serde_json::json!({ "app.session.new": case["value"] }).to_string();
        let read = file::parse(&document, Format::Json).unwrap();
        assert_eq!(
            read.overrides.len() == 1,
            case["accepted"].as_bool().unwrap(),
            "{document}"
        );
        assert_eq!(read.issues.len(), read.overrides.len() ^ 1, "{document}");
    }
}

#[test]
fn generated_hotkey_tables_match_the_captured_defaults_and_overrides() {
    for (name, platform) in platforms().into_iter().take(2) {
        let expected = &oracle()["hotkeys"][name];
        assert_eq!(
            Keymap::defaults(platform).upstream_hotkeys(),
            expected["defaults"],
            "{name}"
        );
        let fixture = array(&oracle()["files"][name])
            .iter()
            .find(|case| case["label"] == "fixture")
            .unwrap();
        let parsed = file::parse(fixture["source"].as_str().unwrap(), Format::Json).unwrap();
        assert_eq!(
            Keymap::new(platform, parsed.overrides).upstream_hotkeys(),
            expected["fixture"],
            "{name}"
        );
    }
}

#[test]
fn keybinding_files_resolve_as_upstream_does() {
    for (name, platform) in platforms() {
        let defaults = array(&oracle()["keybindings"][name]);
        for case in array(&oracle()["files"][name]) {
            let label = format!("{name} {}", case["label"].as_str().unwrap());
            let source = case["source"].as_str().unwrap();
            let changed = case["changed"].as_object().unwrap();
            // Upstream keeps the entries it accepts under their action IDs, before normalizing.
            let accepted: BTreeSet<&str> = case["user"]
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .filter(|id| Action::from_id(id).is_some_and(|action| action.is_upstream()))
                .collect();
            let read = match file::parse(source, Format::Json) {
                Ok(read) => read,
                Err(error) => {
                    // Upstream ignores a file it cannot parse, or whose root is not an object.
                    assert!(
                        changed.is_empty() && accepted.is_empty(),
                        "{label}: {error}"
                    );
                    continue;
                }
            };
            let overridden: BTreeSet<&str> = read
                .overrides
                .iter()
                .map(|(action, _)| action.id())
                .collect();
            assert_eq!(overridden, accepted, "{label}");
            let keymap = Keymap::new(platform, read.overrides);
            for (action, upstream) in Action::ALL[..UPSTREAM_ACTIONS].iter().zip(defaults) {
                let expected = changed.get(action.id()).unwrap_or(&upstream["defaults"]);
                let keys: Vec<&str> = keymap.keys(*action).iter().map(KeyId::raw).collect();
                assert_eq!(keys, strings(expected), "{label} {}", action.id());
                assert_eq!(
                    keymap.configured(*action),
                    accepted.contains(action.id()),
                    "{label} {}",
                    action.id()
                );
            }
        }
    }
}

#[test]
fn key_text_matches_upstream() {
    for (name, darwin) in [("linux", false), ("darwin", true)] {
        for case in array(&oracle()["keytext"][name]) {
            let key = case["key"].as_str().unwrap();
            assert_eq!(
                case["text"],
                format_key_text(key, darwin, false),
                "{name} {key:?}"
            );
            assert_eq!(
                case["display"],
                format_key_text(key, darwin, true),
                "{name} {key:?}"
            );
        }
    }
}

/// The crossterm 0.29 event for each legacy row (`event/sys/unix/parse.rs`): control bytes are
/// Ctrl+letter except Tab, Enter and Backspace (0x7F); 0x1C-0x1F are Ctrl+4 to Ctrl+7, NUL is
/// Ctrl+Space, and an ESC prefix adds Alt. In raw mode a line feed is Ctrl+J, and an uppercase
/// letter carries Shift. Its CSI-u sequence reads as the same key.
fn legacy_event(label: &str) -> KeyEvent {
    let none = KeyModifiers::NONE;
    let ctrl = KeyModifiers::CONTROL;
    let alt = KeyModifiers::ALT;
    let shift = KeyModifiers::SHIFT;
    let (code, modifiers) = match label {
        "ctrl-h" => (KeyCode::Char('h'), ctrl),
        "backspace" => (KeyCode::Backspace, none),
        "alt-backspace" => (KeyCode::Backspace, alt),
        "ctrl-alt-h" => (KeyCode::Char('h'), ctrl | alt),
        "space" => (KeyCode::Char(' '), none),
        "ctrl-space" => (KeyCode::Char(' '), ctrl),
        "alt-space" => (KeyCode::Char(' '), alt),
        "ctrl-4" => (KeyCode::Char('4'), ctrl),
        "ctrl-5" => (KeyCode::Char('5'), ctrl),
        "ctrl-6" => (KeyCode::Char('6'), ctrl),
        "ctrl-7" => (KeyCode::Char('7'), ctrl),
        "ctrl-alt-4" => (KeyCode::Char('4'), ctrl | alt),
        "ctrl-alt-5" => (KeyCode::Char('5'), ctrl | alt),
        "ctrl-alt-7" => (KeyCode::Char('7'), ctrl | alt),
        "ctrl-a" => (KeyCode::Char('a'), ctrl),
        "ctrl-alt-a" => (KeyCode::Char('a'), ctrl | alt),
        "ctrl-p" => (KeyCode::Char('p'), ctrl),
        "shift-p" => (KeyCode::Char('P'), shift),
        "ctrl-shift-p" => (KeyCode::Char('p'), ctrl | shift),
        "tab" => (KeyCode::Tab, none),
        "back-tab" => (KeyCode::BackTab, shift),
        "alt-tab" => (KeyCode::Tab, alt),
        "enter" => (KeyCode::Enter, none),
        "alt-enter" => (KeyCode::Enter, alt),
        "ctrl-j" => (KeyCode::Char('j'), ctrl),
        "escape" => (KeyCode::Esc, none),
        "alt-b" => (KeyCode::Char('b'), alt),
        "alt-f" => (KeyCode::Char('f'), alt),
        "alt-p" => (KeyCode::Char('p'), alt),
        "alt-n" => (KeyCode::Char('n'), alt),
        "alt-shift-b" => (KeyCode::Char('B'), alt | shift),
        "alt-shift-f" => (KeyCode::Char('F'), alt | shift),
        "alt-left" => (KeyCode::Left, alt),
        "ctrl-up" => (KeyCode::Up, ctrl),
        "bang" => (KeyCode::Char('!'), none),
        "shift-bang" => (KeyCode::Char('!'), shift),
        other => panic!("no crossterm event for legacy row {other}"),
    };
    KeyEvent::new(code, modifiers)
}

/// crossterm cannot tell a row's legacy bytes from its CSI-u sequence, so Quip matches every key
/// upstream matches for either. The one addition is Quip's own: a shifted symbol also matches without
/// Shift.
#[test]
fn legacy_input_matches_what_upstream_matches_for_either_encoding() {
    let legacy = &oracle()["legacy"];
    let keys: Vec<KeyId> = strings(&legacy["keys"])
        .into_iter()
        .map(|text| KeyId::parse(text).unwrap())
        .collect();
    for row in array(&legacy["rows"]) {
        let label = row["label"].as_str().unwrap();
        let event = legacy_event(label);
        for (variant, windows_terminal) in [("plain", false), ("windows_terminal", true)] {
            let mut expected = BTreeSet::new();
            for reading in ["legacy", "kitty"] {
                if let Some(matched) = row[reading][variant].as_array() {
                    expected.extend(matched.iter().map(|key| key.as_str().unwrap()));
                }
            }
            if label == "shift-bang" {
                expected.insert("!");
            }
            let platform = Platform {
                windows_terminal,
                ..Platform::default()
            };
            let actual: BTreeSet<&str> = keys
                .iter()
                .filter(|key| key.matches(&event, &platform))
                .map(KeyId::raw)
                .collect();
            assert_eq!(actual, expected, "{label} ({variant})");
        }
    }
}
