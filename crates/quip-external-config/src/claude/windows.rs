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
