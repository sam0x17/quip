use serde::{Deserialize, Serialize};

/// Presentation preferences shared by the settings host and terminal client.
///
/// The defaults are the compact transcript: thinking hidden and every kind of
/// successful tool call folded into one-line rows. [`Appearance::full`] is the
/// full transcript.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Appearance {
    pub hide_thinking: bool,
    pub expand_tool_output: bool,
    /// Which tool calls fold into rows. Left out of a saved file while every
    /// switch keeps its default, so such a file still reads in builds older
    /// than the switches.
    #[serde(skip_serializing_if = "Collapse::is_default")]
    pub collapse: Collapse,
    /// A theme name, or `light/dark` to follow the terminal's appearance. Only
    /// the terminal client interprets it, and absent means the generated
    /// `system` theme. Any bounded string is accepted, so a theme that is
    /// missing or unknown never makes the settings unreadable; the client
    /// falls back to `system` instead. That includes control characters such
    /// as ESC, so a client draws the value only after removing them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            hide_thinking: true,
            expand_tool_output: false,
            collapse: Collapse::default(),
            theme: None,
        }
    }
}

/// The transcript layouts the settings offer by name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranscriptPreset {
    /// Every switch on and thinking hidden.
    Compact,
    /// Every switch off and thinking shown: the full transcript.
    Full,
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

    /// The full transcript: no folded rows, and thinking shown.
    pub fn full() -> Self {
        Self {
            hide_thinking: false,
            expand_tool_output: false,
            collapse: Collapse::none(),
            theme: None,
        }
    }

    /// The preset these values match, if any. Whether tool output starts
    /// expanded is not part of either.
    pub fn preset(&self) -> Option<TranscriptPreset> {
        if self.collapse == Collapse::default() && self.hide_thinking {
            Some(TranscriptPreset::Compact)
        } else if self.collapse == Collapse::none() && !self.hide_thinking {
            Some(TranscriptPreset::Full)
        } else {
            None
        }
    }

    /// Set the switches and thinking of `preset`, keeping the rest.
    pub fn apply(&mut self, preset: TranscriptPreset) {
        let (hide_thinking, collapse) = match preset {
            TranscriptPreset::Compact => (true, Collapse::default()),
            TranscriptPreset::Full => (false, Collapse::none()),
        };
        self.hide_thinking = hide_thinking;
        self.collapse = collapse;
    }
}

/// `[appearance.collapse]`: which kinds of successful tool call the
/// transcript folds into one-line rows. A kind whose switch is off is drawn
/// in a full tool box.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Collapse {
    /// read, grep, find, ls, web search and fetch, load_skill, agent_list,
    /// agent_result and agent_mail_read.
    pub reads: bool,
    /// bash and shell, including commands that exit with a non-zero status.
    pub shell: bool,
    /// edit and write.
    pub changes: bool,
    /// MCP, extension, browser, git and every other tool.
    pub other: bool,
    /// Agent updates, results and status notices.
    pub mail: bool,
}

impl Default for Collapse {
    fn default() -> Self {
        Self {
            reads: true,
            shell: true,
            changes: true,
            other: true,
            mail: true,
        }
    }
}

impl Collapse {
    /// Every switch off.
    pub fn none() -> Self {
        Self {
            reads: false,
            shell: false,
            changes: false,
            other: false,
            mail: false,
        }
    }

    fn is_default(&self) -> bool {
        *self == Self::default()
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

    #[test]
    fn defaults_are_compact_and_the_full_preset_is_full() {
        let compact = Appearance::default();
        assert!(compact.hide_thinking && !compact.expand_tool_output);
        assert_eq!(compact.preset(), Some(TranscriptPreset::Compact));
        assert_eq!(Appearance::full().preset(), Some(TranscriptPreset::Full));
        let mut custom = Appearance::default();
        custom.collapse.changes = false;
        assert_eq!(custom.preset(), None);
        custom.expand_tool_output = true;
        custom.apply(TranscriptPreset::Full);
        assert_eq!(
            custom,
            Appearance {
                expand_tool_output: true,
                ..Appearance::full()
            }
        );
        custom.apply(TranscriptPreset::Compact);
        assert_eq!(custom.preset(), Some(TranscriptPreset::Compact));
        assert!(custom.expand_tool_output);
    }

    #[test]
    fn switches_are_additive_and_left_out_while_they_keep_their_defaults() {
        // A file written before the switches existed still reads.
        let old: Appearance =
            serde_json::from_str(r#"{"hide_thinking":false,"expand_tool_output":true}"#).unwrap();
        assert_eq!(old.collapse, Collapse::default());
        assert!(!old.hide_thinking);
        // Missing switches keep their defaults; unknown ones are refused.
        let partial: Appearance =
            serde_json::from_str(r#"{"collapse":{"changes":false}}"#).unwrap();
        assert!(partial.hide_thinking);
        assert_eq!(
            partial.collapse,
            Collapse {
                changes: false,
                ..Collapse::default()
            }
        );
        assert!(serde_json::from_str::<Appearance>(r#"{"collapse":{"diffs":true}}"#).is_err());
        // Default switches are not written, so older builds can read the file.
        let written = serde_json::to_value(Appearance {
            hide_thinking: false,
            ..Appearance::default()
        })
        .unwrap();
        assert_eq!(
            written,
            serde_json::json!({"hide_thinking": false, "expand_tool_output": false})
        );
        let written = serde_json::to_value(Appearance::full()).unwrap();
        assert_eq!(written["collapse"]["reads"], false);
    }
}
