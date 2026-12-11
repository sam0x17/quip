//! The upstream chat flags, accepted for a new chat and after `resume` and
//! `continue`. A repeated flag's last value wins.

use clap::{ArgAction, ArgMatches, Args, Command, FromArgMatches};
use quip_runtime::chat_setup::{ChatSetup, Diagnostic, ModelRequest};
use quip_types::ThinkingLevel;
use std::{
    iter,
    path::{Path, PathBuf},
};

#[derive(Args, Clone, Debug, Default, PartialEq, Eq)]
pub struct ChatFlags {
    // Declared first: clap's derive reads the fields in declaration order and
    // each field takes its values out of the matches, so this reads where
    // --thinking and --use-theme stand before they take theirs. The order
    // test fails if it moves.
    #[command(flatten)]
    order: DiagnosticOrder,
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
    // The upstream help text, which rustdoc would read as an HTML tag.
    #[arg(
        long,
        value_name = "PATTERN",
        help = "Model pattern or ID (supports \"provider/id\" and optional \":<thinking>\")",
        allow_hyphen_values = true,
        overrides_with = "model"
    )]
    pub model: Option<String>,
    /// Set thinking level: off, minimal, low, medium, high, xhigh, max
    // Every occurrence is kept: each invalid level is warned about, and the
    // last valid one is kept.
    #[arg(
        long,
        value_name = "LEVEL",
        allow_hyphen_values = true,
        action = ArgAction::Append
    )]
    pub thinking: Vec<String>,
    /// List available models (with optional fuzzy search)
    // The next argument is the search unless it starts with `-` or
    // `@`; the argument normalizer attaches it with `=` before clap parses.
    #[arg(
        long = "list-models",
        value_name = "SEARCH",
        num_args = 0..=1,
        require_equals = true,
        overrides_with = "list_models"
    )]
    pub list_models: Option<Option<String>>,
    /// Start the folder's current project MCP servers and extensions in each
    /// chat this command opens; the chat keeps this decision
    // Approves them as "this session only" does, for each chat the process
    // opens, the terminal client's included.
    // Prompts, context files and skills load whatever the decision. The
    // later of the two flags wins.
    #[arg(short = 'a', long, overrides_with_all = ["approve", "no_approve"])]
    pub approve: bool,
    /// Start none of the folder's project MCP servers and extensions in each
    /// chat this command opens; the chat keeps this decision
    #[arg(long, overrides_with_all = ["approve", "no_approve"])]
    pub no_approve: bool,
    /// Load a theme file or directory (can be used multiple times)
    ///
    /// These load after the theme_paths setting and the themes directories
    /// under the config directory and the compatible agent directory, so a theme whose
    /// name one of those already defines keeps that definition, as in upstream. A
    /// relative path starts at the working directory.
    // Upstream takes the next argument as the path, whatever it is. Here a value
    // may start with a dash, but a subcommand name is read as the
    // subcommand, as after the model flags.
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
    // theme name gets the upstream error, as each does in upstream.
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
    /// be chosen by name, as in upstream.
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
        let (approve, no_approve) = match later.trust() {
            Some(_) => (later.approve, later.no_approve),
            None => (self.approve, self.no_approve),
        };
        Self {
            order: DiagnosticOrder(self.order.0.into_iter().chain(later.order.0).collect()),
            provider: later.provider.or(self.provider),
            model: later.model.or(self.model),
            thinking: self.thinking.into_iter().chain(later.thinking).collect(),
            list_models: later.list_models.or(self.list_models),
            approve,
            no_approve,
            theme_paths: self
                .theme_paths
                .into_iter()
                .chain(later.theme_paths)
                .collect(),
            use_theme: self.use_theme.into_iter().chain(later.use_theme).collect(),
            no_themes: self.no_themes || later.no_themes,
        }
    }

    /// `--approve` as `Some(true)`, `--no-approve` as `Some(false)`.
    fn trust(&self) -> Option<bool> {
        if self.approve {
            Some(true)
        } else if self.no_approve {
            Some(false)
        } else {
            None
        }
    }

    /// The chat setup the flags ask for, with the argument diagnostics in
    /// command-line order, as the arguments are read: an unknown thinking
    /// level is a warning, and that occurrence is ignored, and each
    /// `--use-theme` without a theme name is an error.
    pub fn setup(&self) -> (ChatSetup, Vec<Diagnostic>) {
        let mut diagnostics = Vec::new();
        let mut thinking = None;
        let mut levels = self.thinking.iter();
        let mut names = self.use_theme.iter();
        // Values the order does not list, which only flags changed after
        // parsing can have, follow it, each kind in turn.
        let order = self.order.0.iter().copied().chain(
            iter::repeat_n(Diagnosed::Thinking, self.thinking.len())
                .chain(iter::repeat_n(Diagnosed::UseTheme, self.use_theme.len())),
        );
        for flag in order {
            match flag {
                Diagnosed::Thinking => match levels
                    .next()
                    .map(|level| level.parse::<ThinkingLevel>())
                {
                    Some(Ok(level)) => thinking = Some(level),
                    Some(Err(error)) => diagnostics.push(Diagnostic::warning(error.to_string())),
                    None => {}
                },
                Diagnosed::UseTheme => {
                    if let Some(Err(error)) =
                        names.next().map(|name| quip_tui::parse_use_theme(name))
                    {
                        diagnostics.push(Diagnostic::error(error));
                    }
                }
            }
        }
        let setup = ChatSetup {
            models: ModelRequest {
                provider: self.provider.clone(),
                model: self.model.clone(),
                thinking,
            },
            name: None,
            approve: self.trust(),
        };
        (setup, diagnostics)
    }

    /// The terminal's theme options for this run. The last `--use-theme`
    /// with a theme name wins; [`ChatFlags::setup`] reports the others.
    /// `--theme` paths are read as the upstream `resolveCliPaths` reads them: a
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

/// Which of `--thinking` and `--use-theme` each of their values came from,
/// in command-line order, so that their diagnostics print in that order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct DiagnosticOrder(Vec<Diagnosed>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Diagnosed {
    Thinking,
    UseTheme,
}

impl FromArgMatches for DiagnosticOrder {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        // clap numbers each value in one command's arguments in order, a
        // missing --use-theme name included.
        let mut positions: Vec<(usize, Diagnosed)> = [
            ("thinking", Diagnosed::Thinking),
            ("use_theme", Diagnosed::UseTheme),
        ]
        .into_iter()
        .flat_map(|(id, flag)| {
            matches
                .indices_of(id)
                .into_iter()
                .flatten()
                .map(move |index| (index, flag))
        })
        .collect();
        positions.sort_by_key(|(index, _)| *index);
        Ok(Self(positions.into_iter().map(|(_, flag)| flag).collect()))
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        let order = Self::from_arg_matches(matches)?;
        if !order.0.is_empty() {
            *self = order;
        }
        Ok(())
    }
}

/// It adds no flags: it reads where [`ChatFlags`]' own flags stand.
impl Args for DiagnosticOrder {
    fn augment_args(command: Command) -> Command {
        command
    }

    fn augment_args_for_update(command: Command) -> Command {
        command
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
        assert_eq!(setup.models.thinking, Some(ThinkingLevel::Max));
    }

    #[test]
    fn values_may_start_with_a_dash_as_the_next_argument_is_taken() {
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
        assert_eq!(setup.models.thinking, Some(ThinkingLevel::High));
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
    fn the_later_of_approve_and_no_approve_wins() {
        let approve = |argv: &[&str]| parse(argv).setup().0.approve;
        assert_eq!(approve(&[]), None);
        assert_eq!(approve(&["-a"]), Some(true));
        assert_eq!(approve(&["--approve", "--approve"]), Some(true));
        assert_eq!(approve(&["--no-approve"]), Some(false));
        assert_eq!(approve(&["-a", "--no-approve"]), Some(false));
        assert_eq!(approve(&["--no-approve", "--approve"]), Some(true));
        assert_eq!(approve(&["--no-approve", "--no-approve"]), Some(false));
        let merged = |top: &[&str], later: &[&str]| parse(top).then(parse(later)).setup().0.approve;
        assert_eq!(merged(&["-a"], &[]), Some(true));
        assert_eq!(merged(&["-a"], &["--no-approve"]), Some(false));
        assert_eq!(merged(&["--no-approve"], &["-a"]), Some(true));
        assert_eq!(merged(&[], &["--no-approve"]), Some(false));
        assert!(!parse(&["--no-approve"]).is_empty());
    }

    #[test]
    fn a_later_set_of_flags_overrides_each_value_it_gives() {
        let top = parse(&["--model", "a", "--provider", "p", "--thinking", "low"]);
        let later = parse(&["--model", "b", "--thinking", "high"]);
        let merged = top.clone().then(later);
        assert_eq!(merged.model.as_deref(), Some("b"));
        assert_eq!(merged.provider.as_deref(), Some("p"));
        assert_eq!(merged.setup().0.models.thinking, Some(ThinkingLevel::High));
        assert_eq!(top.clone().then(ChatFlags::default()), top);
        assert!(ChatFlags::default().is_empty() && !top.is_empty());
    }

    fn errors(flags: &ChatFlags) -> Vec<String> {
        flags.setup().1.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn theme_flags_reach_the_terminal_as_upstream_reads_them() {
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
        // Each --theme adds a path, which may start with a dash, as upstream takes
        // the next argument. A relative path starts at the working directory
        // and a file URL becomes its path; the terminal resolves `..` and
        // trims each path when it loads, as the upstream resource loader does.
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
        // A leading `~` is the home directory, not a directory named `~`
        // under the working directory; `~name` is not expanded, as in upstream.
        let home = std::env::home_dir().expect("a home directory");
        let flags = parse(&[
            "--theme",
            "~/name.json",
            "--theme",
            "~",
            "--theme",
            "~x.json",
        ]);
        assert_eq!(
            flags.presentation(cwd).theme_paths,
            [home.join("name.json"), home, "/work/~x.json".into()]
        );
        assert_eq!(
            parse(&[]).presentation(cwd),
            quip_tui::Presentation::default()
        );
    }

    const NO_NAME: &str = "Error: --use-theme requires a theme name";

    fn invalid_level(level: &str) -> String {
        format!(
            "Warning: Invalid thinking level \"{level}\". Valid values: off, minimal, low, medium, high, xhigh, max"
        )
    }

    #[test]
    fn each_use_theme_without_a_theme_name_is_the_upstream_error() {
        // Upstream also reports `Unknown option: -` for `--use-theme -`, where
        // clap takes the `-` as the name.
        for argv in [
            &["--use-theme"][..],
            &["--use-theme", ""],
            &["--use-theme", "-"],
            &["--use-theme=-x"],
            &["--use-theme", "dark", "--use-theme"],
        ] {
            assert_eq!(errors(&parse(argv)), [NO_NAME], "{argv:?}");
        }
        // A following flag is not the theme name, as in upstream, and still applies.
        let flags = parse(&["--use-theme", "--no-themes"]);
        assert_eq!(errors(&flags), [NO_NAME]);
        assert!(flags.no_themes);
    }

    #[test]
    fn flag_diagnostics_keep_command_line_order_as_upstream_reports_them() {
        // The upstream parseArgs gives these, in this order, for the same arguments.
        assert_eq!(
            errors(&parse(&["--use-theme", "--thinking", "bogus"])),
            [NO_NAME.to_owned(), invalid_level("bogus")]
        );
        assert_eq!(
            errors(&parse(&[
                "--thinking",
                "bogus",
                "--use-theme",
                "--thinking",
                "x",
                "--use-theme",
                "",
                "--thinking",
                "low",
            ])),
            [
                invalid_level("bogus"),
                NO_NAME.to_owned(),
                invalid_level("x"),
                NO_NAME.to_owned(),
            ]
        );
        // The flags after `resume` follow the top-level ones on the command
        // line, so their diagnostics follow too.
        let top = parse(&["--thinking", "a", "--use-theme"]);
        let later = parse(&["--use-theme", "", "--thinking", "b"]);
        assert_eq!(
            errors(&top.clone().then(later.clone())),
            [
                invalid_level("a"),
                NO_NAME.to_owned(),
                NO_NAME.to_owned(),
                invalid_level("b"),
            ]
        );
        assert_eq!(
            errors(&later.then(top)),
            [
                NO_NAME.to_owned(),
                invalid_level("b"),
                invalid_level("a"),
                NO_NAME.to_owned(),
            ]
        );
        // Values added after parsing still get their diagnostics.
        let mut flags = parse(&["--use-theme"]);
        flags.thinking.push("c".into());
        flags.use_theme.push("-".into());
        assert_eq!(
            errors(&flags),
            [NO_NAME.to_owned(), invalid_level("c"), NO_NAME.to_owned()]
        );
        let (setup, diagnostics) = parse(&["--thinking", "low", "--use-theme", "dark"]).setup();
        assert!(diagnostics.is_empty());
        assert_eq!(setup.models.thinking, Some(ThinkingLevel::Low));
    }

    #[test]
    fn theme_flags_repeat_as_upstream_reads_them() {
        // Upstream takes the next argument as --theme's path even when it is a
        // flag, and --no-themes may be given more than once.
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
