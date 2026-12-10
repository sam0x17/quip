//! Pi's key identifiers (`core/key-id-schema.js`), matched against crossterm key events with
//! Pi's legacy terminal rules (pi-tui `keys.js`), and Pi's key text (`formatKeyText` in
//! `keybinding-hints.js`).

use super::Platform;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

/// Modifier bits, numbered as in Pi.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct Mods(u8);

impl Mods {
    pub(crate) const NONE: Self = Self(0);
    pub(crate) const SHIFT: Self = Self(1);
    pub(crate) const ALT: Self = Self(2);
    pub(crate) const CTRL: Self = Self(4);
    pub(crate) const SUPER: Self = Self(8);
    const CTRL_ALT: Self = Self(4 | 2);
    const ALT_SHIFT: Self = Self(2 | 1);

    pub(crate) const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }
}

/// A key without modifiers. `esc` and `escape` are the same key, as are `return` and `enter`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum BaseKey {
    /// A lowercase ASCII letter, a digit or one of Pi's symbol keys.
    Char(char),
    Escape,
    Enter,
    Tab,
    Space,
    Backspace,
    Delete,
    Insert,
    Clear,
    Home,
    End,
    PageUp,
    PageDown,
    Up,
    Down,
    Left,
    Right,
    F(u8),
}

/// Pi's symbol keys (`SYMBOL_KEYS`).
const SYMBOLS: &str = "`-=[]\\;',./!@#$%^&*()_+|~{}:<>?";
/// The symbols a terminal produces with Shift (`SHIFTED_SYMBOL_KEYS`).
const SHIFTED_SYMBOLS: &str = "~!@#$%^&*()_+|{}:<>?";

const NAMED: &[(&str, BaseKey)] = &[
    ("escape", BaseKey::Escape),
    ("esc", BaseKey::Escape),
    ("enter", BaseKey::Enter),
    ("return", BaseKey::Enter),
    ("tab", BaseKey::Tab),
    ("space", BaseKey::Space),
    ("backspace", BaseKey::Backspace),
    ("delete", BaseKey::Delete),
    ("insert", BaseKey::Insert),
    ("clear", BaseKey::Clear),
    ("home", BaseKey::Home),
    ("end", BaseKey::End),
    ("pageUp", BaseKey::PageUp),
    ("pageDown", BaseKey::PageDown),
    ("up", BaseKey::Up),
    ("down", BaseKey::Down),
    ("left", BaseKey::Left),
    ("right", BaseKey::Right),
];

const MODIFIERS: [(&str, Mods); 4] = [
    ("ctrl", Mods::CTRL),
    ("shift", Mods::SHIFT),
    ("alt", Mods::ALT),
    ("super", Mods::SUPER),
];

impl BaseKey {
    /// One base key as Pi's schema spells it. Spellings are case-sensitive.
    fn parse(text: &str) -> Option<Self> {
        let mut chars = text.chars();
        if let (Some(ch), None) = (chars.next(), chars.clone().next()) {
            return (ch.is_ascii_lowercase() || ch.is_ascii_digit() || SYMBOLS.contains(ch))
                .then_some(Self::Char(ch));
        }
        if let Some((_, key)) = NAMED.iter().find(|(name, _)| *name == text) {
            return Some(*key);
        }
        let number = text.strip_prefix('f')?;
        let n: u8 = number.parse().ok()?;
        ((1..=12).contains(&n) && n.to_string() == number).then_some(Self::F(n))
    }
}

/// A key identifier that failed Pi's schema.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct KeyError;

/// A key as a keybinding names it, such as `ctrl+shift+p` or `pageUp`. The spelling is kept for
/// display; matching uses the parsed modifiers and key.
#[derive(Clone, Debug)]
pub(crate) struct KeyId {
    raw: Box<str>,
    mods: Mods,
    base: BaseKey,
}

impl KeyId {
    /// Parse a key with Pi's schema: up to four distinct modifiers from `ctrl`, `shift`, `alt`
    /// and `super`, each followed by `+`, then one base key.
    pub(crate) fn parse(text: &str) -> Result<Self, KeyError> {
        let mut rest = text;
        let mut mods = Mods::NONE;
        // A base key never ends in `+` except `+` itself, so a modifier prefix can always be taken.
        while let Some((name, modifier)) = MODIFIERS.iter().find(|(name, _)| {
            rest.strip_prefix(name)
                .is_some_and(|tail| tail.starts_with('+') && tail.len() > 1)
        }) {
            if mods.contains(*modifier) {
                return Err(KeyError);
            }
            mods = mods.with(*modifier);
            rest = &rest[name.len() + 1..];
        }
        let base = BaseKey::parse(rest).ok_or(KeyError)?;
        Ok(Self {
            raw: text.into(),
            mods,
            base,
        })
    }

    /// The key as written.
    pub(crate) fn raw(&self) -> &str {
        &self.raw
    }

    /// Whether two keys name the same key press, whatever their spelling.
    pub(crate) fn same_key(&self, other: &Self) -> bool {
        (self.mods, self.base) == (other.mods, other.base)
    }

    /// Whether some key press matches both keys: the same key in another spelling, a shifted
    /// symbol with and without `shift`, or two keys a legacy terminal sends as the same bytes.
    pub(crate) fn overlaps(&self, other: &Self, platform: &Platform) -> bool {
        // Matching depends only on an event's modifiers and key, so an event both keys match
        // reads as one of the keys or as one of the legacy keys.
        let both =
            |event: KeyEvent| self.matches(&event, platform) && other.matches(&event, platform);
        both(press(self.mods, self.base))
            || both(press(other.mods, other.base))
            || LEGACY_ALIASES
                .iter()
                .any(|((mods, base), _)| both(press(*mods, *base)))
    }

    /// Whether a key event is this key. Pi's legacy rules also apply: a legacy terminal sends
    /// some keys as bytes that crossterm reads as a different key, and Pi accepts both.
    pub(crate) fn matches(&self, event: &KeyEvent, platform: &Platform) -> bool {
        let Some((mods, base)) = identity(event) else {
            return false;
        };
        let wanted = (self.mods, self.base);
        if wanted == (mods, base) {
            return true;
        }
        // A shifted symbol names the character typed, so its Shift is optional.
        if let BaseKey::Char(ch) = base
            && SHIFTED_SYMBOLS.contains(ch)
            && wanted == (mods.without(Mods::SHIFT), base)
        {
            return true;
        }
        legacy_aliases(mods, base, platform).contains(&wanted)
    }
}

/// The modifiers and key of a crossterm key event, or `None` when no key identifier can name it:
/// releases, Hyper or Meta, and characters outside Pi's key set.
fn identity(event: &KeyEvent) -> Option<(Mods, BaseKey)> {
    if event.kind == KeyEventKind::Release
        || event
            .modifiers
            .intersects(KeyModifiers::HYPER | KeyModifiers::META)
    {
        return None;
    }
    let mut mods = Mods::NONE;
    for (flag, modifier) in [
        (KeyModifiers::SHIFT, Mods::SHIFT),
        (KeyModifiers::ALT, Mods::ALT),
        (KeyModifiers::CONTROL, Mods::CTRL),
        (KeyModifiers::SUPER, Mods::SUPER),
    ] {
        if event.modifiers.contains(flag) {
            mods = mods.with(modifier);
        }
    }
    let base = match event.code {
        // An uppercase letter is a shifted letter, reported with or without Shift.
        KeyCode::Char(ch) if ch.is_ascii_uppercase() => {
            mods = mods.with(Mods::SHIFT);
            BaseKey::Char(ch.to_ascii_lowercase())
        }
        KeyCode::Char(' ') => BaseKey::Space,
        KeyCode::Char(ch) => BaseKey::parse(ch.encode_utf8(&mut [0; 4]))
            .filter(|key| matches!(key, BaseKey::Char(_)))?,
        KeyCode::Esc => BaseKey::Escape,
        KeyCode::Enter => BaseKey::Enter,
        KeyCode::Tab => BaseKey::Tab,
        KeyCode::BackTab => {
            mods = mods.with(Mods::SHIFT);
            BaseKey::Tab
        }
        KeyCode::Backspace => BaseKey::Backspace,
        KeyCode::Delete => BaseKey::Delete,
        KeyCode::Insert => BaseKey::Insert,
        KeyCode::KeypadBegin => BaseKey::Clear,
        KeyCode::Home => BaseKey::Home,
        KeyCode::End => BaseKey::End,
        KeyCode::PageUp => BaseKey::PageUp,
        KeyCode::PageDown => BaseKey::PageDown,
        KeyCode::Up => BaseKey::Up,
        KeyCode::Down => BaseKey::Down,
        KeyCode::Left => BaseKey::Left,
        KeyCode::Right => BaseKey::Right,
        KeyCode::F(n) if (1..=12).contains(&n) => BaseKey::F(n),
        _ => return None,
    };
    Some((mods, base))
}

/// A key with its modifiers.
type Press = (Mods, BaseKey);

/// The other keys Pi matches for the legacy bytes that crossterm reads as this key.
fn legacy_aliases(mods: Mods, base: BaseKey, platform: &Platform) -> &'static [Press] {
    if (mods, base) == (Mods::CTRL, BaseKey::Char('h')) && platform.windows_terminal {
        return &[(Mods::CTRL, BaseKey::Backspace)];
    }
    LEGACY_ALIASES
        .iter()
        .find(|(read, _)| *read == (mods, base))
        .map_or(&[], |(_, aliases)| aliases)
}

/// Each key crossterm reads from legacy bytes, and the other keys Pi matches for those bytes.
///
/// - Control bytes: Pi's `rawCtrlChar` gives Ctrl+letter and Ctrl+`[ \ ] _ -` their control
///   bytes, so Tab (0x09) is also Ctrl+I, Enter (0x0D) Ctrl+M, Esc (0x1B) Ctrl+[, and
///   crossterm's Ctrl+4, Ctrl+5 and Ctrl+7 (0x1C, 0x1D, 0x1F) are Ctrl+\, Ctrl+] and
///   Ctrl+_ or Ctrl+-. A legacy line feed (0x0A, crossterm's Ctrl+J) is also Enter.
/// - Backspace: 0x08 (crossterm's Ctrl+H) is Backspace, or Ctrl+Backspace in Windows Terminal
///   ([`legacy_aliases`]), and ESC 0x08 (Ctrl+Alt+H) is Alt+Backspace.
/// - Alt: an ESC prefix adds Alt to each of these. ESC b, f, p and n are also Alt+Left, Right, Up
///   and Down, and ESC B and F Alt+Left and Right.
///
/// crossterm cannot tell these bytes from the CSI-u reports of the keys it reads them as, so the
/// aliases also apply to CSI-u terminals.
const LEGACY_ALIASES: &[(Press, &[Press])] = {
    use BaseKey::*;
    use Mods as M;
    &[
        ((M::CTRL, Char('h')), &[(M::NONE, Backspace)]),
        ((M::CTRL_ALT, Char('h')), &[(M::ALT, Backspace)]),
        ((M::CTRL, Char('4')), &[(M::CTRL, Char('\\'))]),
        ((M::CTRL, Char('5')), &[(M::CTRL, Char(']'))]),
        (
            (M::CTRL, Char('7')),
            &[(M::CTRL, Char('_')), (M::CTRL, Char('-'))],
        ),
        ((M::CTRL_ALT, Char('4')), &[(M::CTRL_ALT, Char('\\'))]),
        ((M::CTRL_ALT, Char('5')), &[(M::CTRL_ALT, Char(']'))]),
        (
            (M::CTRL_ALT, Char('7')),
            &[(M::CTRL_ALT, Char('_')), (M::CTRL_ALT, Char('-'))],
        ),
        ((M::NONE, Tab), &[(M::CTRL, Char('i'))]),
        ((M::ALT, Tab), &[(M::CTRL_ALT, Char('i'))]),
        ((M::NONE, Enter), &[(M::CTRL, Char('m'))]),
        ((M::ALT, Enter), &[(M::CTRL_ALT, Char('m'))]),
        ((M::CTRL, Char('j')), &[(M::NONE, Enter)]),
        ((M::NONE, Escape), &[(M::CTRL, Char('['))]),
        ((M::ALT, Char('b')), &[(M::ALT, Left)]),
        ((M::ALT_SHIFT, Char('b')), &[(M::ALT, Left)]),
        ((M::ALT, Char('f')), &[(M::ALT, Right)]),
        ((M::ALT_SHIFT, Char('f')), &[(M::ALT, Right)]),
        ((M::ALT, Char('p')), &[(M::ALT, Up)]),
        ((M::ALT, Char('n')), &[(M::ALT, Down)]),
    ]
};

/// The key event a terminal that reports every key (CSI-u) sends for this modifier set and key.
fn press(mods: Mods, base: BaseKey) -> KeyEvent {
    let mut modifiers = KeyModifiers::NONE;
    for (modifier, flag) in [
        (Mods::SHIFT, KeyModifiers::SHIFT),
        (Mods::ALT, KeyModifiers::ALT),
        (Mods::CTRL, KeyModifiers::CONTROL),
        (Mods::SUPER, KeyModifiers::SUPER),
    ] {
        if mods.contains(modifier) {
            modifiers |= flag;
        }
    }
    let code = match base {
        BaseKey::Char(ch) => KeyCode::Char(ch),
        BaseKey::Space => KeyCode::Char(' '),
        BaseKey::Escape => KeyCode::Esc,
        BaseKey::Enter => KeyCode::Enter,
        BaseKey::Tab => KeyCode::Tab,
        BaseKey::Backspace => KeyCode::Backspace,
        BaseKey::Delete => KeyCode::Delete,
        BaseKey::Insert => KeyCode::Insert,
        BaseKey::Clear => KeyCode::KeypadBegin,
        BaseKey::Home => KeyCode::Home,
        BaseKey::End => KeyCode::End,
        BaseKey::PageUp => KeyCode::PageUp,
        BaseKey::PageDown => KeyCode::PageDown,
        BaseKey::Up => KeyCode::Up,
        BaseKey::Down => KeyCode::Down,
        BaseKey::Left => KeyCode::Left,
        BaseKey::Right => KeyCode::Right,
        BaseKey::F(n) => KeyCode::F(n),
    };
    KeyEvent::new(code, modifiers)
}

/// Pi's `formatKeyText`: each `/`-separated key and each `+`-separated part of it is shown as
/// written, except that `alt` reads `option` on macOS. `capitalize` upper-cases the first
/// character of each part, as `keyDisplayText` does.
pub(crate) fn format_key_text(text: &str, darwin: bool, capitalize: bool) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for (key_index, key) in text.split('/').enumerate() {
        if key_index > 0 {
            out.push('/');
        }
        for (part_index, part) in key.split('+').enumerate() {
            if part_index > 0 {
                out.push('+');
            }
            let part = if darwin && part.to_lowercase() == "alt" {
                "option"
            } else {
                part
            };
            let mut chars = part.chars();
            match chars.next() {
                // JavaScript upper-cases the first UTF-16 unit, which leaves a character outside
                // the Basic Multilingual Plane as it is.
                Some(first) if capitalize && first.len_utf16() == 1 => {
                    out.extend(first.to_uppercase());
                    out.push_str(chars.as_str());
                }
                _ => out.push_str(part),
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(text: &str) -> KeyId {
        KeyId::parse(text).unwrap_or_else(|_| panic!("{text} should parse"))
    }

    fn event(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn parses_modifiers_in_any_order_and_keeps_the_spelling() {
        let parsed = key("shift+ctrl+p");
        assert_eq!(parsed.raw(), "shift+ctrl+p");
        assert_eq!(parsed.mods, Mods::CTRL.with(Mods::SHIFT));
        assert_eq!(parsed.base, BaseKey::Char('p'));
        assert!(parsed.same_key(&key("ctrl+shift+p")));
        assert!(key("esc").same_key(&key("escape")));
        assert!(key("return").same_key(&key("enter")));
        assert!(!key("ctrl+p").same_key(&key("ctrl+shift+p")));
        assert_eq!(key("ctrl++").base, BaseKey::Char('+'));
        assert_eq!(key("f12").base, BaseKey::F(12));
        assert!(KeyId::parse("f01").is_err());
        assert!(KeyId::parse("f+1").is_err());
    }

    #[test]
    fn matches_events_by_modifiers_and_key() {
        let platform = Platform::default();
        let ctrl_shift_p = key("ctrl+shift+p");
        let control_shift = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        assert!(ctrl_shift_p.matches(&event(KeyCode::Char('p'), control_shift), &platform));
        assert!(ctrl_shift_p.matches(&event(KeyCode::Char('P'), control_shift), &platform));
        // An uppercase letter is shifted even when the terminal leaves Shift out.
        assert!(ctrl_shift_p.matches(&event(KeyCode::Char('P'), KeyModifiers::CONTROL), &platform));
        assert!(
            !ctrl_shift_p.matches(&event(KeyCode::Char('p'), KeyModifiers::CONTROL), &platform)
        );
        assert!(key("shift+tab").matches(&event(KeyCode::BackTab, KeyModifiers::NONE), &platform));
        assert!(
            key("ctrl+space").matches(&event(KeyCode::Char(' '), KeyModifiers::CONTROL), &platform)
        );
        assert!(key("f5").matches(&event(KeyCode::F(5), KeyModifiers::NONE), &platform));
        assert!(!key("f5").matches(&event(KeyCode::F(13), KeyModifiers::NONE), &platform));
        assert!(key("clear").matches(&event(KeyCode::KeypadBegin, KeyModifiers::NONE), &platform));
        assert!(!key("a").matches(&event(KeyCode::Char('é'), KeyModifiers::NONE), &platform));
    }

    #[test]
    fn hyper_meta_releases_and_extra_modifiers_never_match() {
        let platform = Platform::default();
        let ctrl_c = key("ctrl+c");
        for modifiers in [
            KeyModifiers::CONTROL | KeyModifiers::HYPER,
            KeyModifiers::CONTROL | KeyModifiers::META,
            KeyModifiers::CONTROL | KeyModifiers::SUPER,
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ] {
            assert!(!ctrl_c.matches(&event(KeyCode::Char('c'), modifiers), &platform));
        }
        let mut release = event(KeyCode::Char('c'), KeyModifiers::CONTROL);
        release.kind = KeyEventKind::Release;
        assert!(!ctrl_c.matches(&release, &platform));
        let mut repeat = release;
        repeat.kind = KeyEventKind::Repeat;
        assert!(ctrl_c.matches(&repeat, &platform));
        assert!(key("super+k").matches(&event(KeyCode::Char('k'), KeyModifiers::SUPER), &platform));
        assert!(!key("k").matches(&event(KeyCode::Char('k'), KeyModifiers::SUPER), &platform));
    }

    #[test]
    fn shifted_symbols_match_with_or_without_shift() {
        let platform = Platform::default();
        let shifted = event(KeyCode::Char('!'), KeyModifiers::SHIFT);
        let plain = event(KeyCode::Char('!'), KeyModifiers::NONE);
        assert!(key("!").matches(&shifted, &platform));
        assert!(key("!").matches(&plain, &platform));
        assert!(key("shift+!").matches(&shifted, &platform));
        assert!(!key("shift+!").matches(&plain, &platform));
        // `-` is not a shifted symbol.
        assert!(!key("-").matches(&event(KeyCode::Char('-'), KeyModifiers::SHIFT), &platform));
    }

    #[test]
    fn keys_overlap_when_one_press_matches_both() {
        let plain = Platform::default();
        let windows_terminal = Platform {
            windows_terminal: true,
            ..Platform::default()
        };
        for (a, b) in [
            ("esc", "escape"),
            ("ctrl+shift+p", "shift+ctrl+p"),
            ("!", "shift+!"),
            ("tab", "ctrl+i"),
            ("enter", "ctrl+m"),
            ("enter", "ctrl+j"),
            ("escape", "ctrl+["),
            ("alt+left", "alt+b"),
            ("alt+left", "alt+shift+b"),
            ("alt+up", "alt+p"),
            // Neither is the key crossterm reads: both are the legacy byte 0x1F.
            ("ctrl+_", "ctrl+-"),
            ("ctrl+alt+_", "ctrl+alt+-"),
        ] {
            assert!(key(a).overlaps(&key(b), &plain), "{a} {b}");
            assert!(key(b).overlaps(&key(a), &plain), "{b} {a}");
        }
        for (a, b) in [
            ("ctrl+p", "ctrl+shift+p"),
            ("-", "shift+-"),
            ("tab", "shift+tab"),
            ("alt+right", "alt+b"),
            ("k", "super+k"),
            ("ctrl+backspace", "backspace"),
        ] {
            assert!(!key(a).overlaps(&key(b), &plain), "{a} {b}");
        }
        assert!(key("ctrl+h").overlaps(&key("backspace"), &plain));
        assert!(!key("ctrl+h").overlaps(&key("ctrl+backspace"), &plain));
        assert!(!key("ctrl+h").overlaps(&key("backspace"), &windows_terminal));
        assert!(key("ctrl+h").overlaps(&key("ctrl+backspace"), &windows_terminal));
    }

    #[test]
    fn a_key_matches_its_own_press() {
        let platform = Platform::default();
        for text in [
            "a",
            "shift+a",
            "ctrl+alt+shift+super+z",
            "!",
            "shift+!",
            "`",
            "ctrl++",
            "space",
            "shift+space",
            "esc",
            "return",
            "shift+tab",
            "clear",
            "pageUp",
            "ctrl+end",
            "f1",
            "alt+f12",
        ] {
            let key = key(text);
            assert!(key.matches(&press(key.mods, key.base), &platform), "{text}");
        }
        for ((mods, base), aliases) in LEGACY_ALIASES {
            let read = press(*mods, *base);
            assert_eq!(identity(&read), Some((*mods, *base)));
            assert!(!aliases.is_empty());
        }
    }

    #[test]
    fn formats_key_text_as_pi() {
        assert_eq!(format_key_text("alt+enter", false, false), "alt+enter");
        assert_eq!(format_key_text("alt+enter", true, false), "option+enter");
        assert_eq!(
            format_key_text("escape/ctrl+alt+]", true, true),
            "Escape/Ctrl+Option+]"
        );
        assert_eq!(format_key_text("ALT+x", true, true), "Option+X");
        assert_eq!(format_key_text("", false, true), "");
        assert_eq!(format_key_text("𐐨+x", false, true), "𐐨+X");
    }
}
