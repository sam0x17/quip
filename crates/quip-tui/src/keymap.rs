//! Upstream-compatible named key bindings: the upstream 1.8 actions with their default keys, user overrides
//! from `~/.quip/keybindings.toml` or `.json` (or the compatible agent's `keybindings.json`), conflict
//! detection, and the upstream key text for hints (see the crate's UPSTREAM-LICENSE).
//!
//! Key bindings belong to the client. Nothing here crosses IPC or reaches the daemon.

pub(crate) mod actions;
pub(crate) mod conflicts;
pub(crate) mod file;
mod hotkeys;
pub(crate) mod key;
#[cfg(test)]
mod oracle;
pub(crate) mod order;

pub(crate) use actions::{Action, Platform};
pub(crate) use key::KeyId;

use crossterm::event::KeyEvent;
use std::{
    collections::HashSet,
    sync::{Arc, LazyLock, OnceLock},
};

/// The global debug command runs before a focused component takes its keys.
pub(crate) static DEBUG_KEY: LazyLock<KeyId> =
    LazyLock::new(|| KeyId::parse("shift+ctrl+d").expect("the debug key follows the key grammar"));

/// The keys of every action: the upstream defaults for the platform, replaced per action by the user's
/// keybinding file.
#[derive(Clone, Debug)]
pub(crate) struct Keymap {
    platform: Platform,
    bindings: Vec<Binding>,
    pub(crate) hints: Hints,
    // One pair per combination of fullscreen, SSH login and chat switch.
    chat_hints: Arc<[OnceLock<ChatHints>; 8]>,
}

#[derive(Debug)]
pub(crate) struct ChatHints {
    pub(crate) interrupt: String,
    pub(crate) exit: String,
}

#[derive(Clone, Debug)]
struct Binding {
    keys: Vec<KeyId>,
    /// The user's file set this action's keys.
    configured: bool,
}

impl Keymap {
    #[cfg(test)]
    pub(crate) fn test_bindings(bindings: &[(Action, &str)]) -> Self {
        Self::new(
            Platform::default(),
            bindings
                .iter()
                .map(|&(action, text)| {
                    let keys = text
                        .split_whitespace()
                        .map(|s| KeyId::parse(s).unwrap())
                        .collect();
                    (action, keys)
                })
                .collect(),
        )
    }

    /// The upstream default keys on this platform.
    pub(crate) fn defaults(platform: Platform) -> Self {
        Self::new(platform, Vec::new())
    }

    /// The defaults with each listed action's keys replaced, as the upstream `KeybindingsManager` does:
    /// an empty list unbinds the action, and a key listed twice counts once.
    pub(crate) fn new(platform: Platform, overrides: Vec<(Action, Vec<KeyId>)>) -> Self {
        let mut bindings: Vec<Binding> = Action::ALL
            .iter()
            .map(|action| Binding {
                keys: action
                    .default_keys(platform)
                    .iter()
                    .map(|text| KeyId::parse(text).expect("default keys follow the key grammar"))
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
            let mut seen = HashSet::new();
            binding
                .keys
                .retain(|key| seen.insert(Box::<str>::from(key.raw())));
        }
        let hints = Hints::new(&bindings, platform);
        Self {
            platform,
            bindings,
            hints,
            chat_hints: Arc::default(),
        }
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
        self.first_enabled(order, event, |_| true)
    }

    /// Keep the contextual Cut shortcut, the drag hint and /hotkeys in sync.
    pub(crate) fn cuts_draft(&self, key: &KeyEvent) -> bool {
        use crossterm::event::{KeyCode, KeyModifiers};
        key.code == KeyCode::Char('x')
            && ((key.modifiers == KeyModifiers::CONTROL
                && self.first_match(order::CHAT, key) == Some(Action::AppMessageCopy))
                || (key.modifiers == KeyModifiers::SUPER
                    && self.first_match(Action::ALL, key).is_none()))
    }

    /// A key can fall through an inactive action, e.g. exit with a nonempty draft.
    pub(crate) fn first_enabled(
        &self,
        order: &[Action],
        event: &KeyEvent,
        enabled: impl Fn(Action) -> bool,
    ) -> Option<Action> {
        order
            .iter()
            .copied()
            .find(|&action| enabled(action) && self.matches(action, event))
    }

    /// Quip's lists without text input also accept the literal j and k.
    pub(crate) fn selection_with_letters(&self, event: &KeyEvent) -> Option<Action> {
        self.first_match(order::SELECT, event).or_else(|| {
            use crossterm::event::KeyCode;
            match event.code {
                KeyCode::Char('j') if event.modifiers.is_empty() => Some(Action::TuiSelectDown),
                KeyCode::Char('k') if event.modifiers.is_empty() => Some(Action::TuiSelectUp),
                _ => None,
            }
        })
    }

    /// Only advertise keys that reach their action in the chat editor
    /// with the menu closed. Manual compaction has its own dispatch order.
    pub(crate) fn chat_hints(&self, fullscreen: bool, ssh: bool, switching: bool) -> &ChatHints {
        use Action::*;
        use actions::Context;
        let index =
            usize::from(fullscreen) | (usize::from(ssh) << 1) | (usize::from(switching) << 2);
        self.chat_hints[index].get_or_init(|| {
            let label = |target| {
                let claimed = order::CHAT
                    .iter()
                    .copied()
                    .take_while(|&action| action != target)
                    .filter(|&action| match action {
                        AppSshLogin => ssh,
                        AppSuspend | AppInterrupt => true,
                        TuiAltScreenSearch => fullscreen,
                        _ if switching => false,
                        _ => match action.info().context {
                            Context::Select => false,
                            Context::AltScreen => fullscreen,
                            _ => true,
                        },
                    })
                    .flat_map(|action| self.keys(action))
                    .chain(std::iter::once(&*DEBUG_KEY))
                    .flat_map(|key| key.presses(&self.platform))
                    .collect::<key::PressSet>();
                let keys = self
                    .keys(target)
                    .iter()
                    .filter(|key| {
                        key.presses(&self.platform)
                            .next()
                            .is_some_and(|press| !claimed.contains(press))
                    })
                    .map(KeyId::raw)
                    .collect::<Vec<_>>();
                key::format_key_text(&keys.join("/"), self.platform.darwin, false)
            };
            ChatHints {
                interrupt: label(AppInterrupt),
                exit: label(AppExit),
            }
        })
    }

    /// Keep compact labels in narrow dialogs until the user changes the binding.
    pub(crate) fn compact_cancel(&self, default: &'static str) -> &str {
        if self.configured(Action::TuiSelectCancel) {
            self.text(Action::TuiSelectCancel)
        } else {
            default
        }
    }

    pub(crate) fn navigation(&self) -> String {
        let up = self.text(Action::TuiSelectUp);
        let down = self.text(Action::TuiSelectDown);
        match (up, down) {
            ("up", "down") => "↑↓".into(),
            ("", key) | (key, "") => key.into(),
            _ => format!("{up}/{down}"),
        }
    }

    pub(crate) fn text(&self, action: Action) -> &str {
        self.hints.text(action)
    }

    pub(crate) fn display(&self, action: Action) -> &str {
        self.hints.display(action)
    }
}

/// Immutable, preformatted labels shared by the client and its cached transcript rows.
/// Each successful keymap replacement creates a new generation.
#[derive(Clone, Debug)]
pub(crate) struct Hints(Arc<[Label]>);

#[derive(Debug)]
struct Label {
    text: String,
    display: String,
}

impl Hints {
    fn new(bindings: &[Binding], platform: Platform) -> Self {
        Self(
            bindings
                .iter()
                .map(|binding| {
                    let joined = binding
                        .keys
                        .iter()
                        .map(KeyId::raw)
                        .collect::<Vec<_>>()
                        .join("/");
                    Label {
                        text: key::format_key_text(&joined, platform.darwin, false),
                        display: key::format_key_text(&joined, platform.darwin, true),
                    }
                })
                .collect(),
        )
    }

    /// Upstream `keyText`, including the platform's spelling of Alt.
    pub(crate) fn text(&self, action: Action) -> &str {
        &self.0[action.index()].text
    }

    /// Inline guidance disappears with the binding it describes.
    pub(crate) fn instruction(&self, action: Action, verb: &str) -> String {
        match self.text(action) {
            "" => String::new(),
            key => format!(" ({key} to {verb})"),
        }
    }

    /// Upstream `keyDisplayText`, with the first letter of each part capitalized.
    pub(crate) fn display(&self, action: Action) -> &str {
        &self.0[action.index()].display
    }

    pub(crate) fn same_generation(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Default for Hints {
    fn default() -> Self {
        // Standalone transcripts and scratch row buffers share the immutable default labels.
        static DEFAULT: OnceLock<Hints> = OnceLock::new();
        DEFAULT
            .get_or_init(|| Keymap::defaults(Platform::default()).hints)
            .clone()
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
        // Only repeated spellings are removed; `esc` stays next to `escape`.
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
