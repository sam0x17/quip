//! Pi-compatible named key bindings: Pi 1.8's actions with their default keys, user overrides
//! from `~/.quip/keybindings.toml` or `.json` (or Pi's own `keybindings.json`), conflict
//! detection, and Pi's key text for hints (see the crate's PI-LICENSE).
//!
//! Key bindings belong to the client. Nothing here crosses IPC or reaches the daemon.

// Key dispatch reads the keymap through these; until then the app only loads and holds it.
#![allow(dead_code)]

pub(crate) mod actions;
pub(crate) mod conflicts;
pub(crate) mod file;
pub(crate) mod key;
#[cfg(test)]
mod oracle;

pub(crate) use actions::{Action, Platform};
pub(crate) use key::KeyId;

use crossterm::event::KeyEvent;

/// The keys of every action: Pi's defaults for the platform, replaced per action by the user's
/// keybinding file.
#[derive(Clone, Debug)]
pub(crate) struct Keymap {
    platform: Platform,
    bindings: Vec<Binding>,
}

#[derive(Clone, Debug)]
struct Binding {
    keys: Vec<KeyId>,
    /// The user's file set this action's keys.
    configured: bool,
}

impl Keymap {
    /// Pi's default keys on this platform.
    pub(crate) fn defaults(platform: Platform) -> Self {
        Self::new(platform, Vec::new())
    }

    /// The defaults with each listed action's keys replaced, as Pi's `KeybindingsManager` does:
    /// an empty list unbinds the action, and a key listed twice counts once.
    pub(crate) fn new(platform: Platform, overrides: Vec<(Action, Vec<KeyId>)>) -> Self {
        let mut bindings: Vec<Binding> = Action::ALL
            .iter()
            .map(|action| Binding {
                keys: action
                    .default_keys(platform)
                    .iter()
                    .map(|text| KeyId::parse(text).expect("default keys follow Pi's grammar"))
                    .collect(),
                configured: false,
            })
            .collect();
        for (action, keys) in overrides {
            bindings[action.index()] = Binding {
                keys,
                configured: true,
            };
        }
        for binding in &mut bindings {
            let mut index = 0;
            while index < binding.keys.len() {
                let raw = binding.keys[index].raw();
                if binding.keys[..index].iter().any(|key| key.raw() == raw) {
                    binding.keys.remove(index);
                } else {
                    index += 1;
                }
            }
        }
        Self { platform, bindings }
    }

    pub(crate) fn platform(&self) -> Platform {
        self.platform
    }

    /// The action's keys, in the order they were written.
    pub(crate) fn keys(&self, action: Action) -> &[KeyId] {
        &self.bindings[action.index()].keys
    }

    /// Whether the user's keybinding file set this action's keys.
    pub(crate) fn configured(&self, action: Action) -> bool {
        self.bindings[action.index()].configured
    }

    /// Whether the event is one of the action's keys.
    pub(crate) fn matches(&self, action: Action, event: &KeyEvent) -> bool {
        self.keys(action)
            .iter()
            .any(|key| key.matches(event, &self.platform))
    }

    /// The first action in `order` whose keys include the event.
    pub(crate) fn first_match(&self, order: &[Action], event: &KeyEvent) -> Option<Action> {
        order
            .iter()
            .copied()
            .find(|action| self.matches(*action, event))
    }

    /// Pi's `keyText`: the action's keys joined with `/`, with `alt` shown as `option` on macOS.
    /// An unbound action has no text.
    pub(crate) fn text(&self, action: Action) -> String {
        self.format(action, false)
    }

    /// Pi's `keyDisplayText`: [`Keymap::text`] with each part capitalized.
    pub(crate) fn display(&self, action: Action) -> String {
        self.format(action, true)
    }

    fn format(&self, action: Action, capitalize: bool) -> String {
        let keys = self.keys(action);
        let joined = keys.iter().map(KeyId::raw).collect::<Vec<_>>().join("/");
        key::format_key_text(&joined, self.platform.darwin, capitalize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyModifiers};

    fn keys(keymap: &Keymap, action: Action) -> Vec<&str> {
        keymap.keys(action).iter().map(KeyId::raw).collect()
    }

    #[test]
    fn overrides_replace_unbind_and_deduplicate() {
        let parse = |texts: &[&str]| -> Vec<KeyId> {
            texts
                .iter()
                .map(|text| KeyId::parse(text).unwrap())
                .collect()
        };
        let keymap = Keymap::new(
            Platform::default(),
            vec![
                (Action::AppToolsExpand, parse(&["ctrl+e"])),
                (Action::TuiEditorCursorLineEnd, Vec::new()),
                (
                    Action::AppInterrupt,
                    parse(&["escape", "alt+c", "escape", "esc"]),
                ),
            ],
        );
        assert_eq!(keys(&keymap, Action::AppToolsExpand), ["ctrl+e"]);
        assert!(keymap.configured(Action::AppToolsExpand));
        assert_eq!(keys(&keymap, Action::TuiEditorCursorLineEnd), [""; 0]);
        assert_eq!(keymap.text(Action::TuiEditorCursorLineEnd), "");
        // Pi removes repeated spellings only; `esc` stays next to `escape`.
        assert_eq!(
            keys(&keymap, Action::AppInterrupt),
            ["escape", "alt+c", "esc"]
        );
        assert_eq!(keys(&keymap, Action::AppModelSelect), ["ctrl+l"]);
        assert!(!keymap.configured(Action::AppModelSelect));

        let ctrl_e = KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert!(keymap.matches(Action::AppToolsExpand, &ctrl_e));
        assert!(!keymap.matches(Action::TuiEditorCursorLineEnd, &ctrl_e));
        let ctrl_o = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
        assert!(!keymap.matches(Action::AppToolsExpand, &ctrl_o));
        assert_eq!(
            keymap.first_match(
                &[Action::TuiEditorCursorLineEnd, Action::AppToolsExpand],
                &ctrl_e
            ),
            Some(Action::AppToolsExpand)
        );
        assert_eq!(keymap.first_match(&[Action::AppToolsExpand], &ctrl_o), None);
    }

    #[test]
    fn text_follows_the_platform() {
        let mac = Keymap::defaults(Platform {
            darwin: true,
            ..Platform::default()
        });
        let linux = Keymap::defaults(Platform::default());
        assert_eq!(mac.text(Action::AppMessageFollowUp), "option+enter");
        assert_eq!(linux.text(Action::AppMessageFollowUp), "alt+enter");
        assert_eq!(
            mac.display(Action::TuiEditorCursorWordLeft),
            "Option+Left/Ctrl+Left/Option+B"
        );
        assert_eq!(linux.display(Action::AppSessionNew), "");
    }
}
