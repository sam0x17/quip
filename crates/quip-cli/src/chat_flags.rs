//! Pi's chat flags, accepted for a new chat and after `resume` and
//! `continue`. A repeated flag's last value wins, as in Pi.

use clap::{ArgAction, Args};
use quip_runtime::chat_setup::{ChatSetup, Diagnostic, ModelRequest};
use quip_types::PiThinkingLevel;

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
}

impl ChatFlags {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// These flags followed by `later`'s, such as a subcommand's after the
    /// top-level ones: each value `later` gives wins.
    pub fn then(self, later: Self) -> Self {
        Self {
            provider: later.provider.or(self.provider),
            model: later.model.or(self.model),
            thinking: self.thinking.into_iter().chain(later.thinking).collect(),
            list_models: later.list_models.or(self.list_models),
        }
    }

    /// The chat setup the flags ask for, with Pi's argument diagnostics: an
    /// unknown thinking level is a warning, and that occurrence is ignored.
    pub fn setup(&self) -> (ChatSetup, Vec<Diagnostic>) {
        let mut diagnostics = Vec::new();
        let mut thinking = None;
        for level in &self.thinking {
            match level.parse::<PiThinkingLevel>() {
                Ok(level) => thinking = Some(level),
                Err(error) => diagnostics.push(Diagnostic::warning(error.to_string())),
            }
        }
        let setup = ChatSetup {
            models: ModelRequest {
                provider: self.provider.clone(),
                model: self.model.clone(),
                thinking,
            },
            name: None,
            tools: None,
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
}
