//! Pi's chat flags, accepted for a new chat and after `resume` and
//! `continue`. A repeated flag's last value wins, as in Pi.

use clap::{ArgAction, Args};
use quip_runtime::chat_setup::{ChatSetup, Diagnostic, ModelRequest};
use quip_types::PiThinkingLevel;
use std::path::{Path, PathBuf};

#[derive(Args, Clone, Debug, Default, PartialEq, Eq)]
pub struct ChatFlags {
    /// Provider to search for --model (requires --model)
    #[arg(
        long,
        value_name = "NAME",
        allow_hyphen_values = true,
        overrides_with = "provider"
    )]
    pub provider: Option<String>,
    /// The model pattern or ID, which may name its provider and end with a
    /// thinking level.
    // Pi's help text, which rustdoc would read as an HTML tag.
    #[arg(
        long,
        value_name = "PATTERN",
        help = "Model pattern or ID (supports \"provider/id\" and optional \":<thinking>\")",
        allow_hyphen_values = true,
        overrides_with = "model"
    )]
    pub model: Option<String>,
    /// Set thinking level: off, minimal, low, medium, high, xhigh, max
    // Every occurrence is kept: Pi warns about each invalid level and keeps
    // the last valid one.
    #[arg(
        long,
        value_name = "LEVEL",
        allow_hyphen_values = true,
        action = ArgAction::Append
    )]
    pub thinking: Vec<String>,
    /// List available models (with optional fuzzy search)
    // Pi takes the next argument as the search unless it starts with `-` or
    // `@`; the argument normalizer attaches it with `=` before clap parses.
    #[arg(
        long = "list-models",
        value_name = "SEARCH",
        num_args = 0..=1,
        require_equals = true,
        overrides_with = "list_models"
    )]
    pub list_models: Option<Option<String>>,
    /// Load a theme file or directory (can be used multiple times)
    ///
    /// These load after the theme_paths setting and the themes directories
    /// under the config directory and Pi's agent directory, so a theme whose
    /// name one of those already defines keeps that definition, as in Pi. A
    /// relative path starts at the working directory.
    // Pi takes the next argument as the path, whatever it is.
    #[arg(
        long = "theme",
        value_name = "PATH",
        allow_hyphen_values = true,
        action = ArgAction::Append
    )]
    pub theme_paths: Vec<PathBuf>,
    /// Set the initial interactive theme for this run
    ///
    /// A theme name, or light/dark to follow the terminal's appearance. It
    /// is not saved, and saving a theme in /settings ends it. Print mode
    /// ignores it.
    // A missing value is kept as an empty one, so each occurrence without a
    // theme name gets Pi's error, as each does in Pi.
    #[arg(
        long,
        value_name = "NAME[/NAME]",
        num_args = 0..=1,
        default_missing_value = "",
        action = ArgAction::Append
    )]
    pub use_theme: Vec<String>,
    /// Disable theme discovery and loading
    ///
    /// The theme_paths setting and the themes directories load nothing.
    /// --theme paths still load, and a theme in a themes directory can still
    /// be chosen by name, as in Pi.
    #[arg(long, overrides_with = "no_themes")]
    pub no_themes: bool,
}

impl ChatFlags {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// These flags followed by `later`'s, such as a subcommand's after the
    /// top-level ones: each value `later` gives wins, and `--theme` paths
    /// add up.
    pub fn then(self, later: Self) -> Self {
        Self {
            provider: later.provider.or(self.provider),
            model: later.model.or(self.model),
            thinking: self.thinking.into_iter().chain(later.thinking).collect(),
            list_models: later.list_models.or(self.list_models),
            theme_paths: self
                .theme_paths
                .into_iter()
                .chain(later.theme_paths)
                .collect(),
            use_theme: self.use_theme.into_iter().chain(later.use_theme).collect(),
            no_themes: self.no_themes || later.no_themes,
        }
    }

    /// The chat setup the flags ask for, with Pi's argument diagnostics: an
    /// unknown thinking level is a warning, and that occurrence is ignored,
    /// and each `--use-theme` without a theme name is an error.
    pub fn setup(&self) -> (ChatSetup, Vec<Diagnostic>) {
        let mut diagnostics = Vec::new();
        let mut thinking = None;
        for level in &self.thinking {
            match level.parse::<PiThinkingLevel>() {
                Ok(level) => thinking = Some(level),
                Err(error) => diagnostics.push(Diagnostic::warning(error.to_string())),
            }
        }
        diagnostics.extend(
            self.use_theme
                .iter()
                .filter_map(|name| quip_tui::parse_use_theme(name).err())
                .map(Diagnostic::error),
        );
        let setup = ChatSetup {
            models: ModelRequest {
                provider: self.provider.clone(),
                model: self.model.clone(),
                thinking,
            },
            name: None,
        };
        (setup, diagnostics)
    }

    /// The terminal's theme options for this run. The last `--use-theme`
    /// with a theme name wins; [`ChatFlags::setup`] reports the others.
    /// `--theme` paths are read as Pi's `resolveCliPaths` reads them: a
    /// leading `~` and a `file://` URL expand, and a relative path starts at
    /// `cwd`, so the paths name the same files each time the terminal loads
    /// its themes.
    pub fn presentation(&self, cwd: &Path) -> quip_tui::Presentation {
        quip_tui::Presentation {
            theme_paths: self
                .theme_paths
                .iter()
                .map(|path| {
                    cwd.join(
                        path.to_str()
                            .map_or_else(|| path.clone(), quip_runtime::normalize_path),
                    )
                })
                .collect(),
            use_theme: self
                .use_theme
                .iter()
                .rev()
                .find_map(|name| quip_tui::parse_use_theme(name).ok()),
            no_themes: self.no_themes,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Command {
        #[command(flatten)]
        chat: ChatFlags,
        prompt: Vec<String>,
    }

    fn parse(argv: &[&str]) -> ChatFlags {
        Command::try_parse_from(std::iter::once("quip").chain(argv.iter().copied()))
            .unwrap()
            .chat
    }

    #[test]
    fn the_last_value_of_each_flag_wins() {
        let flags = parse(&[
            "--model",
            "a",
            "--provider",
            "p",
            "--model",
            "b",
            "--provider",
            "q",
        ]);
        assert_eq!(flags.model.as_deref(), Some("b"));
        assert_eq!(flags.provider.as_deref(), Some("q"));
        let (setup, diagnostics) = parse(&["--thinking", "low", "--thinking", "max"]).setup();
        assert!(diagnostics.is_empty());
        assert_eq!(setup.models.thinking, Some(PiThinkingLevel::Max));
    }

    #[test]
    fn values_may_start_with_a_dash_as_pi_takes_the_next_argument() {
        let flags = parse(&["--model", "-x", "--provider", "--print"]);
        assert_eq!(flags.model.as_deref(), Some("-x"));
        assert_eq!(flags.provider.as_deref(), Some("--print"));
    }

    #[test]
    fn an_invalid_thinking_level_warns_and_keeps_the_last_valid_one() {
        let (setup, diagnostics) = parse(&[
            "--thinking",
            "high",
            "--thinking",
            "bogus",
            "--thinking",
            "High",
        ])
        .setup();
        assert_eq!(setup.models.thinking, Some(PiThinkingLevel::High));
        assert_eq!(
            diagnostics
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            [
                "Warning: Invalid thinking level \"bogus\". Valid values: off, minimal, low, medium, high, xhigh, max",
                "Warning: Invalid thinking level \"High\". Valid values: off, minimal, low, medium, high, xhigh, max",
            ]
        );
        let (setup, diagnostics) = parse(&["--thinking", ""]).setup();
        assert_eq!(setup.models.thinking, None);
        assert_eq!(diagnostics.len(), 1);
    }

    #[test]
    fn a_later_set_of_flags_overrides_each_value_it_gives() {
        let top = parse(&["--model", "a", "--provider", "p", "--thinking", "low"]);
        let later = parse(&["--model", "b", "--thinking", "high"]);
        let merged = top.clone().then(later);
        assert_eq!(merged.model.as_deref(), Some("b"));
        assert_eq!(merged.provider.as_deref(), Some("p"));
        assert_eq!(
            merged.setup().0.models.thinking,
            Some(PiThinkingLevel::High)
        );
        assert_eq!(top.clone().then(ChatFlags::default()), top);
        assert!(ChatFlags::default().is_empty() && !top.is_empty());
    }

    fn errors(flags: &ChatFlags) -> Vec<String> {
        flags.setup().1.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn theme_flags_reach_the_terminal_as_pi_reads_them() {
        let cwd = Path::new("/work");
        for setting in ["light", "light/dark"] {
            let flags = parse(&["--use-theme", setting, "hello"]);
            assert!(errors(&flags).is_empty());
            assert_eq!(
                flags.presentation(cwd),
                quip_tui::Presentation {
                    use_theme: Some(setting.into()),
                    ..quip_tui::Presentation::default()
                }
            );
        }
        // Each --theme adds a path, which may start with a dash, as Pi takes
        // the next argument. A relative path starts at the working directory
        // and a file URL becomes its path; the terminal resolves `..` and
        // trims each path when it loads, as Pi's resource loader does.
        let flags = parse(&[
            "--theme",
            "solarized.json",
            "--theme",
            "../shared",
            "--theme",
            "/abs/dark.json",
            "--theme",
            "file:///abs/my%20theme.json",
            "--theme",
            "--no-themes",
            "--no-themes",
            "--no-themes",
        ]);
        assert!(errors(&flags).is_empty());
        assert_eq!(
            flags.presentation(cwd),
            quip_tui::Presentation {
                theme_paths: vec![
                    "/work/solarized.json".into(),
                    "/work/../shared".into(),
                    "/abs/dark.json".into(),
                    "/abs/my theme.json".into(),
                    "/work/--no-themes".into(),
                ],
                use_theme: None,
                no_themes: true,
            }
        );
        assert_eq!(
            parse(&[]).presentation(cwd),
            quip_tui::Presentation::default()
        );
    }

    #[test]
    fn each_use_theme_without_a_theme_name_is_pis_error() {
        const ERROR: &str = "Error: --use-theme requires a theme name";
        for argv in [
            &["--use-theme"][..],
            &["--use-theme", ""],
            &["--use-theme", "-"],
            &["--use-theme=-x"],
            &["--use-theme", "dark", "--use-theme"],
        ] {
            assert_eq!(errors(&parse(argv)), [ERROR], "{argv:?}");
        }
        // A following flag is not the theme name, as in Pi, and still applies.
        let flags = parse(&["--use-theme", "--no-themes"]);
        assert_eq!(errors(&flags), [ERROR]);
        assert!(flags.no_themes);
        // Each occurrence is reported, after the thinking warnings.
        assert_eq!(
            errors(&parse(&[
                "--use-theme",
                "",
                "--thinking",
                "bogus",
                "--use-theme"
            ])),
            [
                "Warning: Invalid thinking level \"bogus\". Valid values: off, minimal, low, medium, high, xhigh, max",
                ERROR,
                ERROR,
            ]
        );
    }

    #[test]
    fn theme_flags_repeat_as_pi_reads_them() {
        // Pi takes any next argument as --theme's path, and --no-themes may
        // be given more than once.
        let flags = parse(&[
            "--theme",
            "a.json",
            "--theme",
            "--no-themes",
            "--no-themes",
            "--no-themes",
            "--use-theme",
            "light/dark",
            "hello",
        ]);
        assert!(errors(&flags).is_empty());
        assert_eq!(
            flags.theme_paths,
            [PathBuf::from("a.json"), "--no-themes".into()]
        );
        assert_eq!(flags.use_theme, ["light/dark"]);
        assert!(flags.no_themes);
    }

    #[test]
    fn theme_flags_after_resume_follow_the_top_level_ones() {
        let top = parse(&["--theme", "a.json", "--use-theme", "dark"]);
        let later = parse(&["--theme", "b.json", "--use-theme", "light", "--no-themes"]);
        let merged = top.clone().then(later);
        assert_eq!(
            merged.theme_paths,
            [PathBuf::from("a.json"), "b.json".into()]
        );
        assert_eq!(merged.use_theme, ["dark", "light"]);
        assert!(merged.no_themes);
        assert_eq!(
            merged.presentation(Path::new("/work")),
            quip_tui::Presentation {
                theme_paths: vec!["/work/a.json".into(), "/work/b.json".into()],
                use_theme: Some("light".into()),
                no_themes: true,
            }
        );
        assert!(!top.clone().then(ChatFlags::default()).no_themes);
        assert!(parse(&["--no-themes"]).then(top).no_themes);
        assert!(!parse(&["--no-themes"]).is_empty() && !parse(&["--use-theme"]).is_empty());
    }
}
