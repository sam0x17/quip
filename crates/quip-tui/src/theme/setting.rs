//! Pi's theme setting: one theme name, or `light/dark` to follow the terminal's appearance
//! (`parseAutoThemeSetting`, `resolveThemeSetting` and `detectColorFgBgTheme` in `theme.js`).

use super::{Appearance, js_trim};

/// What a theme setting asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ThemeSelection<'a> {
    Single(&'a str),
    Automatic { light: &'a str, dark: &'a str },
}

impl<'a> ThemeSelection<'a> {
    /// Read a setting as Pi does. Any `/` other than one separating two non-empty names makes the
    /// setting unusable, and the caller then uses `system` without a notice. A single name is
    /// used as written, untrimmed.
    pub(crate) fn parse(setting: &'a str) -> Option<Self> {
        if let Some((light, dark)) = parse_auto(setting) {
            Some(Self::Automatic { light, dark })
        } else if setting.contains('/') {
            None
        } else {
            Some(Self::Single(setting))
        }
    }

    /// The theme name for a terminal of the given appearance.
    pub(crate) fn name(self, terminal: Appearance) -> &'a str {
        match self {
            Self::Single(name) => name,
            Self::Automatic { light, .. } if terminal == Appearance::Light => light,
            Self::Automatic { dark, .. } => dark,
        }
    }
}

/// Pi's `parseAutoThemeSetting`: exactly one `/`, with a non-empty name on each side once
/// trimmed.
pub(crate) fn parse_auto(setting: &str) -> Option<(&str, &str)> {
    let (light, dark) = setting.split_once('/')?;
    if dark.contains('/') {
        return None;
    }
    let (light, dark) = (js_trim(light), js_trim(dark));
    (!light.is_empty() && !dark.is_empty()).then_some((light, dark))
}

/// Pi's `resolveThemeSetting`.
pub(crate) fn resolve(setting: &str, terminal: Appearance) -> Option<&str> {
    ThemeSelection::parse(setting).map(|selection| selection.name(terminal))
}

/// The value of `--use-theme`. Pi refuses the flag without a theme name.
// The `--use-theme` flag parses its value with it.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn parse_use_theme(text: &str) -> Result<String, String> {
    if text.is_empty() {
        Err("--use-theme requires a theme name".into())
    } else {
        Ok(text.to_owned())
    }
}

/// Pi's `detectColorFgBgTheme`: the last `;` field of `COLORFGBG` names the background's palette
/// index. Indexes 0-6 and 8 are dark, 7 and 9-15 are light, and anything else is unknown.
pub(crate) fn colorfgbg(value: Option<&str>) -> Option<Appearance> {
    let background = js_trim(value?.rsplit(';').next()?);
    if !(1..=2).contains(&background.len()) || !background.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    match background.parse::<u8>().ok()? {
        0..=6 | 8 => Some(Appearance::Dark),
        7 | 9..=15 => Some(Appearance::Light),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn use_theme_needs_a_name() {
        assert_eq!(
            parse_use_theme(""),
            Err("--use-theme requires a theme name".into())
        );
        assert_eq!(parse_use_theme("light/dark"), Ok("light/dark".into()));
    }

    #[test]
    fn selections_resolve_per_terminal_appearance() {
        let selection = ThemeSelection::parse("solarized / dark").unwrap();
        assert_eq!(
            selection,
            ThemeSelection::Automatic {
                light: "solarized",
                dark: "dark"
            }
        );
        assert_eq!(selection.name(Appearance::Light), "solarized");
        assert_eq!(selection.name(Appearance::Dark), "dark");
        assert_eq!(ThemeSelection::parse("a/b/c"), None);
        assert_eq!(
            ThemeSelection::parse(" light "),
            Some(ThemeSelection::Single(" light "))
        );
    }
}
