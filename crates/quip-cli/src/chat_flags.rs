//! Pi's chat flags, accepted for a new chat and after `resume` and
//! `continue`. A repeated flag's last value wins, as in Pi.

use clap::{ArgAction, Args};
use quip_runtime::chat_setup::{ChatSetup, Diagnostic, ModelRequest};
use quip_types::{NoTools, PiThinkingLevel, ToolFlags, parse_tool_list};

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
    /// Comma-separated allowlist of tool names or patterns (*) to enable
    /// (-t). Only +name/-name entries add to or remove from the defaults
    #[arg(
        long,
        value_name = "TOOLS",
        allow_hyphen_values = true,
        overrides_with_all = ["tools", "short_tools"]
    )]
    pub tools: Option<String>,
    /// `--tools` as `-t`, a separate argument so that a refused list is
    /// named by the flag as typed. Each overrides the other, so only the
    /// last one given is set.
    #[arg(
        short = 't',
        value_name = "TOOLS",
        allow_hyphen_values = true,
        hide = true,
        overrides_with_all = ["tools", "short_tools"]
    )]
    pub short_tools: Option<String>,
    /// Comma-separated denylist of tool names or patterns (*) to disable
    /// (-xt)
    #[arg(
        long = "exclude-tools",
        value_name = "TOOLS",
        allow_hyphen_values = true,
        overrides_with = "exclude_tools"
    )]
    pub exclude_tools: Option<String>,
    /// Disable all tools by default (built-in and extension) (-nt)
    #[arg(long = "no-tools", overrides_with = "no_tools")]
    pub no_tools: bool,
    /// Disable built-in tools by default but keep extension/custom tools
    /// enabled (-nbt)
    #[arg(long = "no-builtin-tools", overrides_with = "no_builtin_tools")]
    pub no_builtin_tools: bool,
    /// Disable MCP servers and their tools
    #[arg(long = "no-mcp", overrides_with = "no_mcp")]
    pub no_mcp: bool,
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
    /// top-level ones: each value `later` gives wins, and a switch either
    /// gives is set.
    pub fn then(self, later: Self) -> Self {
        let later_tools = later.tools.is_some() || later.short_tools.is_some();
        let (tools, short_tools) = if later_tools {
            (later.tools, later.short_tools)
        } else {
            (self.tools, self.short_tools)
        };
        Self {
            provider: later.provider.or(self.provider),
            model: later.model.or(self.model),
            thinking: self.thinking.into_iter().chain(later.thinking).collect(),
            list_models: later.list_models.or(self.list_models),
            tools,
            short_tools,
            exclude_tools: later.exclude_tools.or(self.exclude_tools),
            no_tools: self.no_tools || later.no_tools,
            no_builtin_tools: self.no_builtin_tools || later.no_builtin_tools,
            no_mcp: self.no_mcp || later.no_mcp,
        }
    }

    fn tool_options(&self) -> ToolOptions<'_> {
        ToolOptions {
            tools: ToolOptions::tools(self.tools.as_deref(), self.short_tools.as_deref()),
            exclude_tools: self.exclude_tools.as_deref(),
            no_tools: self.no_tools,
            no_builtin_tools: self.no_builtin_tools,
            no_mcp: self.no_mcp,
        }
    }

    /// The chat setup the flags ask for, with Pi's argument diagnostics: an
    /// unknown thinking level is a warning, and that occurrence is ignored.
    /// A tool list the selection refuses is an error that names its flag as
    /// typed. Any tool flag asks for a whole selection, which replaces the
    /// one a chat saved; none leaves it.
    pub fn setup(&self) -> (ChatSetup, Vec<Diagnostic>) {
        let mut diagnostics = Vec::new();
        let mut thinking = None;
        for level in &self.thinking {
            match level.parse::<PiThinkingLevel>() {
                Ok(level) => thinking = Some(level),
                Err(error) => diagnostics.push(Diagnostic::warning(error.to_string())),
            }
        }
        let tools = self.tool_options().flags().unwrap_or_else(|problem| {
            diagnostics.push(Diagnostic::error(problem));
            None
        });
        let setup = ChatSetup {
            models: ModelRequest {
                provider: self.provider.clone(),
                model: self.model.clone(),
                thinking,
            },
            name: None,
            tools,
        };
        (setup, diagnostics)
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
        let later = parse(&["--tools", "read,+grep", "--no-tools"]);
        let merged = top.clone().then(later);
        assert_eq!(merged.short_tools, None);
        assert_eq!(merged.tools.as_deref(), Some("read,+grep"));
        assert_eq!(merged.exclude_tools.as_deref(), Some("a"));
        assert!(merged.no_mcp && merged.no_tools);
        assert_eq!(
            merged.setup().1[0].message,
            "--tools: tool names cannot be mixed with +name or -name entries"
        );
        let kept = top.clone().then(parse(&["--no-builtin-tools"]));
        assert_eq!(kept.short_tools.as_deref(), Some("read"));
        assert!(kept.no_builtin_tools);
    }
}
