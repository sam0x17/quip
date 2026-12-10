//! What an exported conversation may fill in Claude Code or Codex.
//!
//! The capacity of a target is its compaction point (`limit`), less what the
//! tool itself sends every turn (`overhead`) and room for the next prompt and
//! reply (`first turn`). A fit then fills a share of what is left
//! ([`quip_types::FitPolicy`]); the default share of one half leaves the
//! target room to keep working before it compacts.
//!
//! | Target | limit | overhead | first turn |
//! | --- | --- | --- | --- |
//! | Claude Code | the working window less 33,000 | 30,000 | 16,000 |
//! | Codex | `min(effective, auto-compact)` | 16,000 | 16,000 |
//!
//! Codex also caps response items: 4,000 by default, at most 16,320 (Codex's
//! 16,384 less 64 for its own scaffold items).

use crate::claude::windows::{ClaudeWindow, WindowSource};
use crate::codex::catalog::{CodexWindow, WindowConfig};
use quip_types::{CapacitySource, EXTERNAL_FIRST_TURN_TOKENS, TargetCapacity, TokenCounter};

/// Claude Code's own system prompt, tools, skills and instructions.
pub const CLAUDE_OVERHEAD_TOKENS: u64 = 30_000;

/// Codex's scaffold, measured at about 9,700 tokens, with margin for
/// `AGENTS.md` and skills.
pub const CODEX_OVERHEAD_TOKENS: u64 = 16_000;

/// The response items a Codex export may hold by default.
pub const CODEX_DEFAULT_MAX_ITEMS: u32 = 4_000;

/// The most response items a Codex export may hold.
pub const CODEX_MAX_ITEMS_CAP: u32 = 16_320;

/// The target whose capacity is wanted, with its resolved window.
#[derive(Clone, Copy, Debug)]
pub enum CapacityTarget<'a> {
    Claude(&'a ClaudeWindow),
    Codex {
        window: &'a CodexWindow,
        /// The configuration the window came from, to say where the limit
        /// came from.
        config: &'a WindowConfig,
        /// A response-item budget; `None` for the default. Clamped to
        /// `1..=CODEX_MAX_ITEMS_CAP`.
        max_items: Option<u32>,
    },
}

/// The capacity of an export target.
pub fn target_capacity(target: CapacityTarget<'_>) -> TargetCapacity {
    match target {
        CapacityTarget::Claude(window) => TargetCapacity {
            limit_tokens: window.threshold,
            overhead_tokens: CLAUDE_OVERHEAD_TOKENS,
            first_turn_tokens: EXTERNAL_FIRST_TURN_TOKENS,
            item_cap: None,
            counter: TokenCounter::ClaudeEstimate,
            image_tier: None,
            source: match window.source {
                WindowSource::Table | WindowSource::UnknownModel => CapacitySource::Table,
                WindowSource::MaxContextTokens(_) | WindowSource::AutoCompactEnv(_) => {
                    CapacitySource::Env
                }
                WindowSource::AutoCompactSetting(_) => CapacitySource::Setting,
            },
        },
        CapacityTarget::Codex {
            window,
            config,
            max_items,
        } => TargetCapacity {
            limit_tokens: window.working,
            overhead_tokens: CODEX_OVERHEAD_TOKENS,
            first_turn_tokens: EXTERNAL_FIRST_TURN_TOKENS,
            item_cap: Some(
                max_items
                    .unwrap_or(CODEX_DEFAULT_MAX_ITEMS)
                    .clamp(1, CODEX_MAX_ITEMS_CAP),
            ),
            counter: TokenCounter::OpenAiEstimate,
            image_tier: None,
            source: if config.model_context_window.is_some()
                || config.model_auto_compact_token_limit.is_some()
            {
                CapacitySource::Setting
            } else if window.assumed {
                CapacitySource::Table
            } else {
                CapacitySource::Catalog
            },
        },
    }
}
