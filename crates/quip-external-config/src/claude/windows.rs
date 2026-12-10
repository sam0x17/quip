//! Claude Code's working window and compaction threshold.
//!
//! One function for both designs: interchange sizes exports with it, and the
//! external provider uses it as a Claude-backed chat's default ceiling. It
//! applies no floor; each caller applies its own.

use super::env::{ClaudeEnv, EnvSource};
use super::models::{ApiWindow, ONE_MILLION, ResolvedClaudeModel, TWO_HUNDRED_K, api_window};
use super::settings::{ClaudeLayerKind, ClaudeSettings};

/// Claude Code's autocompact buffer: the threshold is the working window
/// minus this.
pub const AUTOCOMPACT_BUFFER: u64 = 33_000;

/// The working window Quip assumes for 1M models. Claude Code reported 400K
/// under an account experiment and 1M without it; Quip cannot see
/// experiments, so it takes the smaller value.
pub const ONE_MILLION_WORKING: u64 = 400_000;

/// Where the working window came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "from")]
pub enum WindowSource {
    /// The model table's default.
    Table,
    /// An unknown model sized by `CLAUDE_CODE_MAX_CONTEXT_TOKENS`.
    MaxContextTokens(EnvSource),
    /// An unknown model sized at the 200K assumption.
    UnknownModel,
    /// `CLAUDE_CODE_AUTO_COMPACT_WINDOW` from the effective environment.
    AutoCompactEnv(EnvSource),
    /// `autoCompactWindow` from a settings layer.
    AutoCompactSetting(ClaudeLayerKind),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ClaudeWindow {
    /// The API context window after `CLAUDE_CODE_DISABLE_1M_CONTEXT`.
    pub context: u64,
    /// Claude Code's working window, at most `context`.
    pub working: u64,
    /// Where Claude Code compacts: `working - 33,000`.
    pub threshold: u64,
    pub source: WindowSource,
    /// Whether the model was in the table.
    pub known_model: bool,
}

/// Computes the window Claude Code would work in:
///
/// 1. the table's API window (unknown ids: `CLAUDE_CODE_MAX_CONTEXT_TOKENS`,
///    else 200K);
/// 2. `CLAUDE_CODE_DISABLE_1M_CONTEXT` caps it at 200K;
/// 3. the working window defaults to 400K for 1M models and to the context
///    otherwise;
/// 4. `CLAUDE_CODE_AUTO_COMPACT_WINDOW` from the effective environment (so a
///    settings `env` value beats the shell), else `autoCompactWindow` from the
///    managed layer, else the user layer, replaces it, capped at the context;
/// 5. the threshold is the working window minus 33,000.
pub fn working_window(
    model: &ResolvedClaudeModel,
    env: &ClaudeEnv,
    settings: &ClaudeSettings,
) -> ClaudeWindow {
    let (mut context, mut source, known_model) = match api_window(model) {
        ApiWindow::Known(window) => (window, WindowSource::Table, true),
        ApiWindow::Unknown => match env
            .number("CLAUDE_CODE_MAX_CONTEXT_TOKENS")
            .filter(|(tokens, _)| *tokens > 0)
        {
            Some((tokens, from)) => (tokens, WindowSource::MaxContextTokens(from), false),
            None => (TWO_HUNDRED_K, WindowSource::UnknownModel, false),
        },
    };
    if env.is_truthy("CLAUDE_CODE_DISABLE_1M_CONTEXT") {
        context = context.min(TWO_HUNDRED_K);
    }
    let mut working = if known_model && context == ONE_MILLION {
        ONE_MILLION_WORKING
    } else {
        context
    };
    let configured = env
        .number("CLAUDE_CODE_AUTO_COMPACT_WINDOW")
        .filter(|(window, _)| *window > 0)
        .map(|(window, from)| (window, WindowSource::AutoCompactEnv(from)))
        .or_else(|| {
            settings
                .auto_compact_window()
                .filter(|(window, _)| *window > 0)
                .map(|(window, layer)| (window, WindowSource::AutoCompactSetting(layer)))
        });
    if let Some((window, from)) = configured {
        working = window;
        source = from;
    }
    working = working.min(context);
    ClaudeWindow {
        context,
        working,
        threshold: working.saturating_sub(AUTOCOMPACT_BUFFER),
        source,
        known_model,
    }
}

/// Where a model's default ceiling came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "from")]
pub enum ContextDefaultSource {
    /// The model's whole window: it has no smaller choice.
    Window,
    /// Quip's 400K spend default for metered 1M models ("400K
    /// (Recommended)"; EP §19 D2).
    SpendDefault,
    /// `[providers.claude] default_context`.
    QuipSetting,
    /// `CLAUDE_CODE_AUTO_COMPACT_WINDOW` from the effective environment.
    AutoCompactEnv(EnvSource),
    /// `autoCompactWindow` from a settings layer.
    AutoCompactSetting(ClaudeLayerKind),
}

/// The context ceilings a Claude model offers and its default (EP §5.6.1
/// item 4, §6.4).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ContextChoices {
    /// Ascending and distinct; the last is the largest ceiling.
    pub choices: Vec<u64>,
    pub default: u64,
    pub source: ContextDefaultSource,
    /// `CLAUDE_CODE_DISABLE_1M_CONTEXT` capped a 1M model at 200K.
    pub capped_by_disable_1m: bool,
}

impl ContextChoices {
    /// Whether the default is Quip's spend default, which the TUI labels
    /// `400K (Recommended)`.
    pub fn recommended(&self) -> bool {
        self.source == ContextDefaultSource::SpendDefault
    }

    /// The ceiling for a chat: its stored choice, else the default, lowered
    /// to the largest choice not above it (or the smallest choice).
    pub fn effective(&self, stored: Option<u64>) -> u64 {
        let wanted = stored.unwrap_or(self.default);
        self.choices
            .iter()
            .copied()
            .rev()
            .find(|choice| *choice <= wanted)
            .or_else(|| self.choices.first().copied())
            .unwrap_or(wanted)
    }
}

/// The context choices for `model`:
///
/// - a 1M window gives `[200,000, 400,000, 1,000,000]` with the default
///   400,000; any other window `[window]`. Unknown ids take
///   `CLAUDE_CODE_MAX_CONTEXT_TOKENS`, else 200,000;
/// - `CLAUDE_CODE_DISABLE_1M_CONTEXT` caps the choices at 200,000;
/// - `quip_default` (`[providers.claude] default_context`), else
///   `CLAUDE_CODE_AUTO_COMPACT_WINDOW`, else `autoCompactWindow`, sets the
///   default, clamped to `[minimum, largest]`, and joins the choices.
///
/// With `honor` false the Claude Code knobs are ignored. `minimum` is the
/// caller's floor: Quip passes its smallest ceiling plus the 33,000 tokens
/// Claude Code keeps below the window.
pub fn context_choices(
    model: &ResolvedClaudeModel,
    env: &ClaudeEnv,
    settings: &ClaudeSettings,
    honor: bool,
    quip_default: Option<u64>,
    minimum: u64,
) -> ContextChoices {
    let window = match api_window(model) {
        ApiWindow::Known(window) => window,
        ApiWindow::Unknown => honor
            .then(|| env.number("CLAUDE_CODE_MAX_CONTEXT_TOKENS"))
            .flatten()
            .map(|(tokens, _)| tokens)
            .filter(|tokens| *tokens > 0)
            .unwrap_or(TWO_HUNDRED_K),
    };
    let capped = honor && env.is_truthy("CLAUDE_CODE_DISABLE_1M_CONTEXT") && window > TWO_HUNDRED_K;
    let largest = if capped { TWO_HUNDRED_K } else { window };
    let (mut choices, mut default, mut source) = if largest == ONE_MILLION {
        (
            vec![TWO_HUNDRED_K, ONE_MILLION_WORKING, ONE_MILLION],
            ONE_MILLION_WORKING,
            ContextDefaultSource::SpendDefault,
        )
    } else {
        (vec![largest], largest, ContextDefaultSource::Window)
    };
    let configured = quip_default
        .filter(|tokens| *tokens > 0)
        .map(|tokens| (tokens, ContextDefaultSource::QuipSetting))
        .or_else(|| {
            if !honor {
                return None;
            }
            env.number("CLAUDE_CODE_AUTO_COMPACT_WINDOW")
                .filter(|(tokens, _)| *tokens > 0)
                .map(|(tokens, from)| (tokens, ContextDefaultSource::AutoCompactEnv(from)))
                .or_else(|| {
                    settings
                        .auto_compact_window()
                        .filter(|(tokens, _)| *tokens > 0)
                        .map(|(tokens, layer)| {
                            (tokens, ContextDefaultSource::AutoCompactSetting(layer))
                        })
                })
        });
    if let Some((tokens, from)) = configured {
        default = tokens.clamp(minimum.min(largest), largest);
        source = from;
        choices.push(default);
    }
    choices.sort_unstable();
    choices.dedup();
    ContextChoices {
        choices,
        default,
        source,
        capped_by_disable_1m: capped,
    }
}
