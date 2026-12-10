use serde::{Deserialize, Serialize};

/// Presentation preferences shared by the settings host and terminal client.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Appearance {
    pub hide_thinking: bool,
    pub expand_tool_output: bool,
    /// A theme name, or `light/dark` to follow the terminal's appearance, as in
    /// Pi's `theme` setting. Only the terminal client interprets it, and absent
    /// means Pi's generated `system` theme. Any bounded string is accepted, so
    /// a theme that is missing or unknown never makes the settings unreadable;
    /// the client falls back to `system` instead. That includes control
    /// characters such as ESC, so a client draws the value only after
    /// removing them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
}

impl Appearance {
    /// The longest theme setting accepted, in bytes.
    pub const MAX_THEME_BYTES: usize = 4096;

    /// Checks bounds only: the client decides what a theme name means.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self
            .theme
            .as_ref()
            .is_some_and(|theme| theme.len() > Self::MAX_THEME_BYTES || theme.contains('\0'))
        {
            return Err("appearance theme must be at most 4096 bytes without NUL");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_theme_is_checked_for_its_bounds_only() {
        let theme = |text: &str| Appearance {
            theme: Some(text.into()),
            ..Appearance::default()
        };
        for accepted in [
            "",
            "dark",
            "light/dark",
            "a/b/c",
            " padded ",
            "no such theme",
            // Escape sequences load too; the client strips them when it draws.
            "\u{1b}[31mred",
            "\u{1b}]52;c;aGk=\u{7}",
            &"é".repeat(Appearance::MAX_THEME_BYTES / 2),
        ] {
            assert_eq!(theme(accepted).validate(), Ok(()), "{accepted:?}");
        }
        assert_eq!(Appearance::default().validate(), Ok(()));
        for refused in ["x".repeat(Appearance::MAX_THEME_BYTES + 1), "dark\0".into()] {
            assert_eq!(
                theme(&refused).validate(),
                Err("appearance theme must be at most 4096 bytes without NUL")
            );
        }
    }
}
