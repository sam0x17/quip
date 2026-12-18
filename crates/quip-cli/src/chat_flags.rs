//! The chat flags, accepted for a new chat and after `resume` and
//! `continue`. Resource paths and appended prompts accumulate in order.
//! The last value of a scalar flag wins. Each `--thinking` level
//! and each tool list is checked as it is read, so a problem is reported for
//! every one, in command-line order, and the last valid one wins.
//!
//! The reference CLI's flags that Quip does not implement parse too, so that
//! each is refused with the reason it is missing. Normalize multi-letter
//! shortcuts first so, for instance, `-ns` never names the chat `s`.

use clap::{Arg, ArgAction, ArgMatches, Args, FromArgMatches, parser::ValueSource};
use quip_runtime::{
    chat_setup::{ChatSetup, Diagnostic, ModelRequest},
    model_select::parse_scope,
};
use quip_types::{NoTools, ThinkingLevel, ToolFlags, parse_tool_list};
use std::path::{Path, PathBuf};

/// The chat flags as clap reads them. [`ChatFlags`] puts the flags whose
/// every occurrence counts back in command-line order.
#[derive(Args, Clone, Debug, Default)]
struct ChatArgs {
    /// Provider to search for --model (requires --model)
    #[arg(
        long,
        value_name = "NAME",
        allow_hyphen_values = true,
        overrides_with = "provider"
    )]
    provider: Option<String>,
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
    model: Option<String>,
    /// Set thinking level: off, minimal, low, medium, high, xhigh, max
    #[arg(
        long,
        value_name = "LEVEL",
        allow_hyphen_values = true,
        action = ArgAction::Append
    )]
    thinking: Vec<String>,
    /// Comma-separated model patterns for Ctrl+P cycling. Supports globs
    /// (provider/*, *sonnet*) and fuzzy matching
    #[arg(
        long,
        value_name = "PATTERNS",
        allow_hyphen_values = true,
        overrides_with = "models"
    )]
    models: Option<String>,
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
    list_models: Option<Option<String>>,
    /// Start the folder's current project MCP servers and extensions in each
    /// chat this command opens; the chat keeps this decision
    // Approves them as "this session only" does, for each chat the process
    // opens, the terminal client's included.
    // Prompts, context files and skills load whatever the decision. The
    // later of the two flags wins.
    #[arg(short = 'a', long, overrides_with_all = ["approve", "no_approve"])]
    approve: bool,
    /// Start none of the folder's project MCP servers and extensions in each
    /// chat this command opens; the chat keeps this decision
    #[arg(long, overrides_with_all = ["approve", "no_approve"])]
    no_approve: bool,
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
    theme_paths: Vec<PathBuf>,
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
    use_theme: Vec<String>,
    /// Disable theme discovery and loading
    ///
    /// The theme_paths setting and the themes directories load nothing.
    /// --theme paths still load, and a theme in a themes directory can still
    /// be chosen by name, as in upstream.
    #[arg(long, overrides_with = "no_themes")]
    no_themes: bool,
    #[command(flatten)]
    resources: crate::launch_resources::ResourceArgs,
    /// Skip automatic update checks for this launch
    ///
    /// Selected providers, tools and servers can still use the network.
    #[arg(long, overrides_with = "offline")]
    offline: bool,
    /// Comma-separated allowlist of tool names or patterns (*) to enable
    /// (-t). Only +name/-name entries add to or remove from the defaults
    #[arg(
        long,
        value_name = "TOOLS",
        allow_hyphen_values = true,
        action = ArgAction::Append
    )]
    tools: Vec<String>,
    /// `--tools` as `-t`, a separate argument so that a refused list is
    /// named by the flag as typed.
    #[arg(
        short = 't',
        value_name = "TOOLS",
        allow_hyphen_values = true,
        hide = true,
        action = ArgAction::Append
    )]
    short_tools: Vec<String>,
    /// Comma-separated denylist of tool names or patterns (*) to disable
    /// (-xt). Applies to all tools, MCP tools included
    #[arg(
        long = "exclude-tools",
        value_name = "TOOLS",
        allow_hyphen_values = true,
        action = ArgAction::Append
    )]
    exclude_tools: Vec<String>,
    /// Disable all tools by default (built-in and extension) (-nt)
    #[arg(long = "no-tools", overrides_with = "no_tools")]
    no_tools: bool,
    /// Disable built-in tools by default but keep extension/custom tools
    /// enabled (-nbt)
    #[arg(long = "no-builtin-tools", overrides_with = "no_builtin_tools")]
    no_builtin_tools: bool,
    /// Disable MCP servers and their tools
    #[arg(long = "no-mcp", overrides_with = "no_mcp")]
    no_mcp: bool,
    /// Set session display name
    #[arg(
        short = 'n',
        long,
        value_name = "NAME",
        allow_hyphen_values = true,
        overrides_with = "name"
    )]
    name: Option<String>,
    /// Open or create a session with this exact ID in the current directory
    #[arg(
        long,
        value_name = "ID",
        allow_hyphen_values = true,
        overrides_with = "session_id"
    )]
    session_id: Option<String>,
    /// Fork a session by file path or full/partial ID into the current
    /// directory
    #[arg(
        long,
        value_name = "PATH|ID",
        allow_hyphen_values = true,
        overrides_with = "fork"
    )]
    fork: Option<String>,
}

/// The longest chat name the journal stores, in bytes.
const MAX_NAME_BYTES: usize = 1024;

/// The chat flags. Clap parses them as [`ChatArgs`] declares them, and the
/// flags whose every occurrence counts are kept in command-line order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChatFlags {
    pub provider: Option<String>,
    pub model: Option<String>,
    /// `--models`, as given.
    pub models: Option<String>,
    pub list_models: Option<Option<String>>,
    /// `--approve` or `-a`; the later of it and `--no-approve` wins.
    pub approve: bool,
    pub no_approve: bool,
    /// Every `--theme`, in command-line order.
    pub theme_paths: Vec<PathBuf>,
    pub no_themes: bool,
    pub offline: bool,
    pub resources: crate::launch_resources::ResourceArgs,
    pub no_tools: bool,
    pub no_builtin_tools: bool,
    pub no_mcp: bool,
    /// `--name` or `-n`, as given.
    pub name: Option<String>,
    /// `--fork`, as given: a chat's ID or the start of it, or a session
    /// file.
    pub fork: Option<String>,
    pub session_id: Option<String>,
    /// Every `--thinking`, `--use-theme`, `--tools` (or `-t`) and
    /// `--exclude-tools`, with its value, in command-line order.
    pub ordered: Vec<OrderedFlag>,
}

/// A flag that is checked each time it is given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OrderedFlag {
    Thinking(String),
    /// `--use-theme`, with an empty value when it was given without one.
    UseTheme(String),
    /// `--tools` or `-t`, as typed, with its list.
    Tools(&'static str, String),
    ExcludeTools(String),
    /// A flag Quip does not implement, by its long spelling without the
    /// dashes, where it was first given.
    Unsupported(&'static str),
}

/// A flag of the reference CLI that Quip does not implement.
struct Unsupported {
    /// The long spelling, without its dashes, which is also the argument's
    /// ID.
    long: &'static str,
    reason: &'static str,
}

impl Unsupported {
    fn arg(&self) -> Arg {
        Arg::new(self.long)
            .long(self.long)
            .hide(true)
            .value_name("VALUE")
            .allow_hyphen_values(true)
            .action(ArgAction::Append)
    }

    fn refusal(&self) -> Diagnostic {
        Diagnostic::error(self.reason)
    }
}

const UNSUPPORTED: [Unsupported; 3] = [
    Unsupported {
        long: "agent-dir",
        reason: "--agent-dir is not supported; use --config-dir",
    },
    Unsupported {
        long: "session-dir",
        reason: "--session-dir is not supported; use --state-dir",
    },
    Unsupported {
        long: "api-key",
        reason: "--api-key is not supported; configure the endpoint's auth in settings",
    },
];

impl Args for ChatFlags {
    fn group_id() -> Option<clap::Id> {
        ChatArgs::group_id()
    }

    fn augment_args(command: clap::Command) -> clap::Command {
        ChatArgs::augment_args(command).args(UNSUPPORTED.iter().map(Unsupported::arg))
    }

    fn augment_args_for_update(command: clap::Command) -> clap::Command {
        ChatArgs::augment_args_for_update(command).args(UNSUPPORTED.iter().map(Unsupported::arg))
    }
}

impl FromArgMatches for ChatFlags {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        Self::from_arg_matches_mut(&mut matches.clone())
    }

    fn from_arg_matches_mut(matches: &mut ArgMatches) -> Result<Self, clap::Error> {
        // Where each value stood, read before `ChatArgs` takes the values.
        // Indices count from the start of the command whose matches these
        // are, so a subcommand's start again at its name.
        let positions = |id: &str| -> Vec<usize> {
            matches
                .indices_of(id)
                .map(Iterator::collect)
                .unwrap_or_default()
        };
        let (thinking_at, theme_at, tools_at, short_at, exclude_at) = (
            positions("thinking"),
            positions("use_theme"),
            positions("tools"),
            positions("short_tools"),
            positions("exclude_tools"),
        );
        let mut ordered: Vec<(usize, OrderedFlag)> = UNSUPPORTED
            .iter()
            .filter(|flag| matches.value_source(flag.long) == Some(ValueSource::CommandLine))
            .filter_map(|flag| {
                let first = positions(flag.long).into_iter().min()?;
                Some((first, OrderedFlag::Unsupported(flag.long)))
            })
            .collect();
        let args = ChatArgs::from_arg_matches_mut(matches)?;
        ordered.extend(
            thinking_at
                .into_iter()
                .zip(args.thinking.into_iter().map(OrderedFlag::Thinking)),
        );
        // clap numbers a `--use-theme` without its value too.
        ordered.extend(
            theme_at
                .into_iter()
                .zip(args.use_theme.into_iter().map(OrderedFlag::UseTheme)),
        );
        ordered.extend(
            tools_at.into_iter().zip(
                args.tools
                    .into_iter()
                    .map(|list| OrderedFlag::Tools("--tools", list)),
            ),
        );
        ordered.extend(
            short_at.into_iter().zip(
                args.short_tools
                    .into_iter()
                    .map(|list| OrderedFlag::Tools("-t", list)),
            ),
        );
        ordered.extend(
            exclude_at.into_iter().zip(
                args.exclude_tools
                    .into_iter()
                    .map(OrderedFlag::ExcludeTools),
            ),
        );
        ordered.sort_by_key(|(index, _)| *index);
        Ok(Self {
            provider: args.provider,
            model: args.model,
            models: args.models,
            list_models: args.list_models,
            approve: args.approve,
            no_approve: args.no_approve,
            theme_paths: args.theme_paths,
            no_themes: args.no_themes,
            offline: args.offline,
            resources: args.resources,
            no_tools: args.no_tools,
            no_builtin_tools: args.no_builtin_tools,
            no_mcp: args.no_mcp,
            name: args.name,
            fork: args.fork,
            session_id: args.session_id,
            ordered: ordered.into_iter().map(|(_, flag)| flag).collect(),
        })
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        *self = std::mem::take(self).then(Self::from_arg_matches(matches)?);
        Ok(())
    }
}

/// Tool options as a command line gave them, before they become a chat's
/// tool selection.
#[derive(Clone, Copy, Debug, Default)]
pub struct ToolOptions<'a> {
    /// `--tools` or `-t`, as typed, with its value.
    pub tools: Option<(&'static str, &'a str)>,
    pub exclude_tools: Option<&'a str>,
    pub no_tools: bool,
    pub no_builtin_tools: bool,
    pub no_mcp: bool,
}

impl<'a> ToolOptions<'a> {
    /// The tool list of `--tools` and of `-t`, at most one of which is set,
    /// with the flag that gave it.
    pub fn tools(
        tools: Option<&'a str>,
        short: Option<&'a str>,
    ) -> Option<(&'static str, &'a str)> {
        match (tools, short) {
            (None, Some(tools)) => Some(("-t", tools)),
            (tools, _) => tools.map(|tools| ("--tools", tools)),
        }
    }

    /// The whole selection the options ask for, or `None` when none was
    /// given, which leaves a saved selection alone. Each list is split on
    /// commas, with each entry trimmed and empty ones dropped, and
    /// `--no-tools` wins over `--no-builtin-tools`. A list the selection
    /// refuses is named by its flag as typed, as in `-t: tool names cannot
    /// be mixed with +name or -name entries`.
    pub fn flags(&self) -> Result<Option<ToolFlags>, String> {
        if self.tools.is_none()
            && self.exclude_tools.is_none()
            && !self.no_tools
            && !self.no_builtin_tools
            && !self.no_mcp
        {
            return Ok(None);
        }
        let flags = ToolFlags {
            tools: self.tools.map(|(_, tools)| parse_tool_list(tools)),
            no_tools: if self.no_tools {
                Some(NoTools::All)
            } else if self.no_builtin_tools {
                Some(NoTools::Builtin)
            } else {
                None
            },
            exclude: self.exclude_tools.map(parse_tool_list).unwrap_or_default(),
            no_mcp: self.no_mcp,
        };
        let tools_flag = self.tools.map_or("--tools", |(flag, _)| flag);
        flags.validate_flags(tools_flag, "--exclude-tools")?;
        Ok(Some(flags))
    }
}

impl ChatFlags {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// These flags followed by `later`'s, such as a subcommand's after the
    /// top-level ones: each value `later` gives wins, a switch either gives
    /// is set, `--theme` paths add up, and `later`'s ordered flags follow
    /// these.
    pub fn then(self, later: Self) -> Self {
        let (approve, no_approve) = match later.trust() {
            Some(_) => (later.approve, later.no_approve),
            None => (self.approve, self.no_approve),
        };
        Self {
            provider: later.provider.or(self.provider),
            model: later.model.or(self.model),
            models: later.models.or(self.models),
            list_models: later.list_models.or(self.list_models),
            approve,
            no_approve,
            theme_paths: self
                .theme_paths
                .into_iter()
                .chain(later.theme_paths)
                .collect(),
            no_themes: self.no_themes || later.no_themes,
            offline: self.offline || later.offline,
            resources: self.resources.then(later.resources),
            no_tools: self.no_tools || later.no_tools,
            no_builtin_tools: self.no_builtin_tools || later.no_builtin_tools,
            no_mcp: self.no_mcp || later.no_mcp,
            name: later.name.or(self.name),
            fork: later.fork.or(self.fork),
            session_id: later.session_id.or(self.session_id),
            ordered: self.ordered.into_iter().chain(later.ordered).collect(),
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

    /// Each `--use-theme` value, in command-line order.
    pub fn use_themes(&self) -> impl DoubleEndedIterator<Item = &str> {
        self.ordered.iter().filter_map(|flag| match flag {
            OrderedFlag::UseTheme(name) => Some(name.as_str()),
            _ => None,
        })
    }

    /// The chat setup the flags ask for, with the argument diagnostics in
    /// command-line order: an unknown thinking level is a warning, and that
    /// occurrence is ignored; each `--use-theme` without a theme name is an
    /// error; a tool list the selection refuses is an error
    /// that names its flag as typed; a flag Quip does not implement is an
    /// error that says why. The last valid level and list win. Any tool flag
    /// asks for a whole selection, which replaces the one a chat saved; none
    /// leaves it. The name is trimmed, and an empty one, or one the journal
    /// cannot store, is an error after the others.
    pub fn setup(&self) -> (ChatSetup, Vec<Diagnostic>) {
        let mut diagnostics = Vec::new();
        let mut thinking = None;
        let mut tools = None;
        let mut exclude_tools = None;
        let mut refused = false;
        let mut unsupported = Vec::new();
        for flag in &self.ordered {
            // Each list is checked on its own, as the flag that gave it.
            let alone = match flag {
                OrderedFlag::Thinking(level) => {
                    match level.parse::<ThinkingLevel>() {
                        Ok(level) => thinking = Some(level),
                        Err(error) => diagnostics.push(Diagnostic::warning(error.to_string())),
                    }
                    continue;
                }
                OrderedFlag::UseTheme(name) => {
                    if let Err(error) = quip_tui::parse_use_theme(name) {
                        diagnostics.push(Diagnostic::error(error));
                    }
                    continue;
                }
                // Refused once, where it was first given, also when both
                // the top-level flags and a subcommand's give it.
                OrderedFlag::Unsupported(long) => {
                    if !unsupported.contains(long)
                        && let Some(flag) = UNSUPPORTED.iter().find(|flag| flag.long == *long)
                    {
                        unsupported.push(*long);
                        diagnostics.push(flag.refusal());
                    }
                    continue;
                }
                OrderedFlag::Tools(flag, list) => ToolOptions {
                    tools: Some((flag, list)),
                    ..ToolOptions::default()
                },
                OrderedFlag::ExcludeTools(list) => ToolOptions {
                    exclude_tools: Some(list),
                    ..ToolOptions::default()
                },
            };
            match alone.flags() {
                Ok(_) => {
                    tools = alone.tools.or(tools);
                    exclude_tools = alone.exclude_tools.or(exclude_tools);
                }
                Err(problem) => {
                    refused = true;
                    diagnostics.push(Diagnostic::error(problem));
                }
            }
        }
        let options = ToolOptions {
            tools,
            exclude_tools,
            no_tools: self.no_tools,
            no_builtin_tools: self.no_builtin_tools,
            no_mcp: self.no_mcp,
        };
        let tools = if refused {
            None
        } else {
            options.flags().unwrap_or_else(|problem| {
                diagnostics.push(Diagnostic::error(problem));
                None
            })
        };
        let name = self.name.as_deref().map(str::trim).and_then(|name| {
            let problem = if name.is_empty() {
                "--name requires a non-empty value"
            } else if name.len() > MAX_NAME_BYTES || name.chars().any(char::is_control) {
                "--name must be one line of at most 1024 bytes"
            } else {
                return Some(name.to_owned());
            };
            diagnostics.push(Diagnostic::error(problem));
            None
        });
        let setup = ChatSetup {
            models: ModelRequest {
                provider: self.provider.clone(),
                model: self.model.clone(),
                thinking,
                scope: self.models.as_deref().map(parse_scope),
            },
            name,
            tools,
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
                .use_themes()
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
    fn resource_flags_resolve_relative_to_the_launch_and_append_in_argument_order() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path();
        std::fs::write(cwd.join("prompt.md"), "\u{feff}file contents").unwrap();
        let flags = parse(&[
            "--skill",
            "prompt.md",
            "--no-skills",
            "--no-context-files",
            "--system-prompt",
            "old",
            "--append-system-prompt",
            "first",
        ])
        .then(parse(&[
            "--no-prompt-templates",
            "--prompt-template",
            "prompt.md",
            "--no-extensions",
            "--system-prompt",
            "prompt.md",
            "--append-system-prompt",
            "prompt.md",
            "--append-system-prompt",
            "last",
        ]));
        let resources = flags.resources.resolve(cwd).unwrap();
        assert!(
            resources.no_skills
                && resources.no_prompt_templates
                && resources.no_context_files
                && resources.extensions.no_extensions
        );
        assert_eq!(resources.skills, [cwd.join("prompt.md")]);
        assert_eq!(resources.templates, resources.skills);
        assert_eq!(resources.system_prompt.as_deref(), Some("file contents"));
        assert_eq!(
            resources.append_system_prompt,
            "first\n\nfile contents\n\nlast"
        );
        assert!(!format!("{resources:?}").contains("file contents"));

        let secret = "private-prompt.md";
        std::fs::write(
            cwd.join(secret),
            vec![b'a'; quip_types::MAX_SYSTEM_PROMPT_BYTES],
        )
        .unwrap();
        let oversized = parse(&["--system-prompt", secret, "--append-system-prompt", "more"]);
        let error = oversized.resources.resolve(cwd).unwrap_err().to_string();
        assert!(!error.contains(secret));
        assert!(!format!("{:?}", oversized.resources).contains(secret));
    }

    #[test]
    fn explicit_extensions_follow_argument_order_and_sort_directory_entries() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path();
        std::fs::create_dir(cwd.join("bundle")).unwrap();
        for file in ["single", "bundle/zulu", "bundle/alpha", "bundle/.hidden"] {
            let path = cwd.join(file);
            std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        std::fs::write(cwd.join("bundle/notes"), "text").unwrap();
        let flags = parse(&["-e", "single", "--no-extensions", "--extension", "bundle"]);
        let selection = flags.resources.resolve(cwd).unwrap();
        assert!(selection.extensions.no_extensions);
        assert_eq!(
            selection.extensions.paths,
            [
                cwd.join("single"),
                cwd.join("bundle/alpha"),
                cwd.join("bundle/zulu")
            ]
        );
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

    /// `--fork` keeps its value as given, even one that starts with a dash,
    /// and a later one wins, also from a subcommand's flags.
    #[test]
    fn the_last_fork_wins_as_given() {
        let flags = parse(&["--fork", "3f2a", "--fork", "-chat.jsonl"]);
        assert_eq!(flags.fork.as_deref(), Some("-chat.jsonl"));
        assert!(!flags.is_empty());
        assert_eq!(flags.setup().1, Vec::new());
        let merged = parse(&["--fork", "a"]).then(parse(&["--fork", "b"]));
        assert_eq!(merged.fork.as_deref(), Some("b"));
        let kept = parse(&["--fork", "a"]).then(parse(&[]));
        assert_eq!(kept.fork.as_deref(), Some("a"));
    }

    #[test]
    fn the_last_models_value_wins_and_splits_into_patterns() {
        let (setup, diagnostics) = parse(&[
            "--models",
            "nosuch",
            "--models",
            " sonnet:high ,, claude/*,",
        ])
        .setup();
        assert!(diagnostics.is_empty());
        assert_eq!(
            setup.models.scope,
            Some(vec!["sonnet:high".to_owned(), "claude/*".to_owned()])
        );
        // An empty value gives no pattern, which clears a saved scope.
        for empty in [" , ", ""] {
            assert_eq!(
                parse(&["--models", empty]).setup().0.models.scope,
                Some(Vec::new())
            );
        }
        assert_eq!(parse(&[]).setup().0.models.scope, None);
        // A pattern may start with a dash, and a later set of flags wins.
        let top = parse(&["--models", "-x"]);
        assert_eq!(top.models.as_deref(), Some("-x"));
        assert!(!top.is_empty());
        let merged = top.clone().then(parse(&["--models", "b"]));
        assert_eq!(merged.models.as_deref(), Some("b"));
        assert_eq!(top.clone().then(ChatFlags::default()), top);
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

    fn tools(argv: &[&str]) -> Option<ToolFlags> {
        let (setup, diagnostics) = parse(argv).setup();
        assert!(diagnostics.is_empty(), "{argv:?}: {diagnostics:?}");
        setup.tools
    }

    fn strings(entries: &[&str]) -> Vec<String> {
        entries.iter().map(|entry| (*entry).to_owned()).collect()
    }

    #[test]
    fn tool_flags_ask_for_a_whole_selection_and_none_leave_it() {
        assert_eq!(tools(&[]), None);
        assert_eq!(tools(&["--model", "m"]), None);
        assert_eq!(
            tools(&[
                "--tools",
                " read , grep,,",
                "--exclude-tools",
                "mcp__*",
                "--no-mcp",
                "--no-builtin-tools",
            ]),
            Some(ToolFlags {
                tools: Some(strings(&["read", "grep"])),
                no_tools: Some(NoTools::Builtin),
                exclude: strings(&["mcp__*"]),
                no_mcp: true,
            })
        );
        // An empty list enables nothing; an empty exclusion still replaces a
        // saved selection, with one that selects every tool.
        assert_eq!(
            tools(&["--tools", ""]),
            Some(ToolFlags {
                tools: Some(Vec::new()),
                ..ToolFlags::default()
            })
        );
        assert_eq!(
            tools(&["--exclude-tools", " , "]),
            Some(ToolFlags::default())
        );
        // --no-tools wins over --no-builtin-tools, in either order.
        for argv in [
            &["--no-builtin-tools", "--no-tools"][..],
            &["--no-tools", "--no-builtin-tools", "--no-tools"],
        ] {
            assert_eq!(
                tools(argv),
                Some(ToolFlags {
                    no_tools: Some(NoTools::All),
                    ..ToolFlags::default()
                }),
                "{argv:?}"
            );
        }
        // Modifiers go with --no-tools.
        assert_eq!(
            tools(&["--no-tools", "-t", "+read"]),
            Some(ToolFlags {
                tools: Some(strings(&["+read"])),
                no_tools: Some(NoTools::All),
                ..ToolFlags::default()
            })
        );
    }

    #[test]
    fn the_last_tool_list_wins_whether_typed_as_t_or_tools() {
        for argv in [
            &["--tools", "read", "-t", "-bash"][..],
            &["-t", "read", "--tools", "grep", "-t-bash"],
            &["--tools=read", "-t=-bash"],
            &["-t", "read", "--tools", "-bash"],
        ] {
            assert_eq!(
                tools(argv),
                Some(ToolFlags {
                    tools: Some(strings(&["-bash"])),
                    ..ToolFlags::default()
                }),
                "{argv:?}"
            );
        }
        assert_eq!(
            tools(&["--exclude-tools", "a", "--exclude-tools=b"]),
            Some(ToolFlags {
                exclude: strings(&["b"]),
                ..ToolFlags::default()
            })
        );
    }

    #[test]
    fn a_refused_tool_list_is_an_error_naming_its_flag_as_typed() {
        for (argv, error) in [
            (
                &["--tools", "read,+grep"][..],
                "Error: --tools: tool names cannot be mixed with +name or -name entries",
            ),
            (
                &["-t", "read,-bash"],
                "Error: -t: tool names cannot be mixed with +name or -name entries",
            ),
            (
                &["-t", "+gr*p"],
                "Error: -t: +name and -name entries take exact tool names, not patterns: +gr*p",
            ),
            (
                &["-t", "read", "--tools", "+gr*p"],
                "Error: --tools: +name and -name entries take exact tool names, not patterns: +gr*p",
            ),
            (
                &["--exclude-tools", "a\u{7}"],
                "Error: --exclude-tools entries must be nonempty single lines of at most 256 bytes",
            ),
        ] {
            let (setup, diagnostics) = parse(argv).setup();
            assert_eq!(setup.tools, None, "{argv:?}");
            assert_eq!(
                diagnostics
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>(),
                [error],
                "{argv:?}"
            );
        }
    }

    #[test]
    fn a_later_tool_list_replaces_an_earlier_one_with_its_spelling() {
        let top = parse(&["-t", "read", "--exclude-tools", "a", "--no-mcp"]);
        let later = parse(&["--tools", "+grep", "--no-tools"]);
        let merged = top.clone().then(later);
        assert_eq!(
            merged.ordered,
            [
                OrderedFlag::Tools("-t", "read".into()),
                OrderedFlag::ExcludeTools("a".into()),
                OrderedFlag::Tools("--tools", "+grep".into()),
            ]
        );
        assert!(merged.no_mcp && merged.no_tools);
        assert_eq!(
            merged.setup().0.tools,
            Some(ToolFlags {
                tools: Some(strings(&["+grep"])),
                no_tools: Some(NoTools::All),
                exclude: strings(&["a"]),
                no_mcp: true,
            })
        );
        let refused = top.clone().then(parse(&["--tools", "read,+grep"]));
        assert_eq!(
            refused.setup().1,
            [Diagnostic::error(
                "--tools: tool names cannot be mixed with +name or -name entries"
            )]
        );
        let kept = top.clone().then(parse(&["--no-builtin-tools"]));
        assert_eq!(
            kept.setup().0.tools.unwrap().tools,
            Some(strings(&["read"]))
        );
        assert!(kept.no_builtin_tools);
    }

    fn messages(argv: &[&str]) -> Vec<String> {
        parse(argv)
            .setup()
            .1
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    /// Each list is checked as it is read, so a list a later one replaces is
    /// still refused, and the last valid list is the one kept.
    #[test]
    fn every_tool_list_is_checked_and_the_last_valid_one_wins() {
        assert_eq!(
            messages(&["--tools", "read,+grep", "--tools", "read"]),
            ["Error: --tools: tool names cannot be mixed with +name or -name entries"]
        );
        assert_eq!(
            messages(&["-t", "+gr*p", "--tools", "read,-bash", "-t", "read"]),
            [
                "Error: -t: +name and -name entries take exact tool names, not patterns: +gr*p",
                "Error: --tools: tool names cannot be mixed with +name or -name entries",
            ]
        );
        assert_eq!(
            messages(&["--exclude-tools", "a\u{7}", "--exclude-tools", "b"]),
            ["Error: --exclude-tools entries must be nonempty single lines of at most 256 bytes"]
        );
        assert_eq!(
            tools(&["--exclude-tools", "a", "--tools", "read", "-t", "grep"]),
            Some(ToolFlags {
                tools: Some(strings(&["grep"])),
                exclude: strings(&["a"]),
                ..ToolFlags::default()
            })
        );
    }

    #[test]
    fn the_name_is_trimmed_and_the_last_one_wins() {
        let name = |argv: &[&str]| {
            let (setup, diagnostics) = parse(argv).setup();
            assert!(diagnostics.is_empty(), "{argv:?}: {diagnostics:?}");
            setup.name
        };
        assert_eq!(name(&[]), None);
        assert_eq!(
            name(&["-n", " Refactor auth "]).as_deref(),
            Some("Refactor auth")
        );
        assert_eq!(name(&["--name", "a", "-n", "b"]).as_deref(), Some("b"));
        assert_eq!(name(&["--name=c"]).as_deref(), Some("c"));
        // The value is the next argument, whatever it is.
        assert_eq!(name(&["-n", "-nt"]).as_deref(), Some("-nt"));
        assert_eq!(name(&["--name", "--print"]).as_deref(), Some("--print"));
        // Inner spaces stay, and so does the longest name the journal keeps.
        let longest = "é".repeat(MAX_NAME_BYTES / 2);
        assert_eq!(name(&["-n", &longest]), Some(longest.clone()));
        // A subcommand's name wins over the top-level one.
        let merged = parse(&["-n", "top"]).then(parse(&["--model", "m"]));
        assert_eq!(merged.setup().0.name.as_deref(), Some("top"));
        let merged = parse(&["-n", "top"]).then(parse(&["-n", "later"]));
        assert_eq!(merged.setup().0.name.as_deref(), Some("later"));
        assert!(!parse(&["-n", "x"]).is_empty());
    }

    #[test]
    fn an_empty_multi_line_or_too_long_name_is_an_error() {
        let long = "x".repeat(MAX_NAME_BYTES + 1);
        for (argv, error) in [
            (
                &["--name", ""][..],
                "Error: --name requires a non-empty value",
            ),
            (&["-n", " \t "], "Error: --name requires a non-empty value"),
            // Only the last name counts.
            (
                &["-n", "ok", "-n", ""],
                "Error: --name requires a non-empty value",
            ),
            (
                &["-n", "two\nlines"],
                "Error: --name must be one line of at most 1024 bytes",
            ),
            (
                &["-n", "bell\u{7}"],
                "Error: --name must be one line of at most 1024 bytes",
            ),
            (
                &["-n", &long],
                "Error: --name must be one line of at most 1024 bytes",
            ),
        ] {
            let (setup, diagnostics) = parse(argv).setup();
            assert_eq!(setup.name, None, "{argv:?}");
            assert_eq!(
                diagnostics
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>(),
                [error],
                "{argv:?}"
            );
        }
        assert!(messages(&["-n", "", "-n", "fine"]).is_empty());
        // The name's error follows the flags' own.
        assert_eq!(
            messages(&["-n", "", "--thinking", "bogus"]),
            [
                "Warning: Invalid thinking level \"bogus\". Valid values: off, minimal, low, medium, high, xhigh, max",
                "Error: --name requires a non-empty value",
            ]
        );
    }

    #[test]
    fn offline_only_affects_launch_and_survives_merging_chat_arguments() {
        let flags = parse(&["--offline", "--offline"]);
        assert!(flags.offline);
        assert!(!parse(&[]).offline);
        assert_eq!(flags.setup(), parse(&[]).setup());
        assert!(parse(&[]).then(flags.clone()).offline);
        assert!(flags.then(parse(&["--no-mcp"])).offline);
    }

    #[test]
    fn each_flag_quip_does_not_implement_is_refused_with_its_reason() {
        for (argv, expected) in [
            (
                &["--session-dir", "/tmp/s"][..],
                "Error: --session-dir is not supported; use --state-dir".to_owned(),
            ),
            (
                &["--api-key", "secret"],
                "Error: --api-key is not supported; configure the endpoint's auth in settings"
                    .to_owned(),
            ),
        ] {
            assert_eq!(messages(argv), [expected], "{argv:?}");
            let flags = parse(argv);
            assert!(!flags.is_empty(), "{argv:?}");
        }
    }

    /// A value is taken whatever it is, so it never becomes the prompt or
    /// another flag, and the value itself is never repeated.
    #[test]
    fn an_unsupported_flag_takes_its_value_and_is_refused_once() {
        let command = |argv: &[&str]| {
            Command::try_parse_from(std::iter::once("quip").chain(argv.iter().copied())).unwrap()
        };
        let parsed = command(&[
            "--api-key",
            "--print",
            "--session-dir",
            "a",
            "--session-dir",
            "b",
            "hi",
        ]);
        assert_eq!(parsed.prompt, ["hi"]);
        let expected = [
            Diagnostic::error(
                "--api-key is not supported; configure the endpoint's auth in settings",
            ),
            Diagnostic::error("--session-dir is not supported; use --state-dir"),
        ];
        assert_eq!(parsed.chat.setup().1, expected);
        let merged =
            parse(&["--api-key", "a"]).then(parse(&["--api-key", "b", "--session-dir", "s"]));
        assert_eq!(merged.setup().1, expected);
        use clap::CommandFactory;
        let help = Command::command().render_long_help().to_string();
        assert!(
            !help.contains("--session-dir") && !help.contains("--api-key"),
            "{help}"
        );
    }

    /// Diagnostics follow the command line, each flag's problem where the
    /// flag stands, and a subcommand's flags follow the top-level ones.
    #[test]
    fn diagnostics_follow_the_command_line() {
        let warning = "Warning: Invalid thinking level \"bogus\". Valid values: off, minimal, low, medium, high, xhigh, max";
        let error = "Error: -t: tool names cannot be mixed with +name or -name entries";
        assert_eq!(
            messages(&["-t", "read,+grep", "--thinking", "bogus", "hi"]),
            [error, warning]
        );
        assert_eq!(
            messages(&["--thinking", "bogus", "-t", "read,+grep"]),
            [warning, error]
        );
        assert_eq!(
            messages(&["--session-dir", "x", "-t", "read,+grep", "--api-key", "s"]),
            [
                "Error: --session-dir is not supported; use --state-dir",
                error,
                "Error: --api-key is not supported; configure the endpoint's auth in settings",
            ]
        );
        let top = parse(&["--thinking", "bogus"]);
        let later = parse(&["-t", "read,+grep", "--thinking", "bogus"]);
        assert_eq!(
            top.then(later)
                .setup()
                .1
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            [warning, error, warning]
        );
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
        flags.ordered.push(OrderedFlag::Thinking("c".into()));
        flags.ordered.push(OrderedFlag::UseTheme("-".into()));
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
        assert_eq!(flags.use_themes().collect::<Vec<_>>(), ["light/dark"]);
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
        assert_eq!(merged.use_themes().collect::<Vec<_>>(), ["dark", "light"]);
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
