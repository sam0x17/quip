//! Capacity and fit vocabulary for moving conversations between Quip, Claude
//! Code and Codex. These are plain data: the planner lives in `quip-agent`,
//! and no request or event carries them yet.

use serde::{Deserialize, Serialize};

/// The default share of a destination's usable window an import or export
/// fills, so the destination can keep working before it compacts.
pub const FILL_DEFAULT: f64 = 0.5;

/// A destination whose usable window is smaller than this is too small.
pub const MIN_USABLE_TOKENS: u64 = 8_192;

/// The largest budget a fit plans with. No real window comes near it; the
/// clamp keeps budget arithmetic far from overflow when a configured or
/// catalog limit is garbage.
pub const MAX_BUDGET_TOKENS: u64 = 1 << 40;

/// Room left for the next prompt and the first reply in a Quip chat.
pub const QUIP_FIRST_TURN_TOKENS: u64 = 8_000;

/// The same room in Claude Code or Codex.
pub const EXTERNAL_FIRST_TURN_TOKENS: u64 = 16_000;

/// The tool another conversation came from or goes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalAgent {
    ClaudeCode,
    Codex,
}

impl ExternalAgent {
    /// The product name used in notices and summaries.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex",
        }
    }
}

/// How a destination's token use is counted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenCounter {
    /// The Quip engine's own tokenizer, verified after planning.
    QuipExact,
    /// UTF-8 bytes plus one eighth, the executor's fallback.
    QuipConservative,
    /// About 2.8 bytes per token plus 10%, for Claude exports.
    ClaudeEstimate,
    /// About 3.0 bytes per token plus 10%, for Codex exports.
    OpenAiEstimate,
}

/// Where a capacity's limit came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapacitySource {
    Table,
    Env,
    Setting,
    Catalog,
    ChatCeiling,
    User,
}

/// What a destination can hold.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetCapacity {
    /// Where the destination compacts or fails.
    pub limit_tokens: u64,
    /// The destination's own system prompt, tools, skills and instructions.
    pub overhead_tokens: u64,
    /// Room for the next prompt and the first reply.
    pub first_turn_tokens: u64,
    /// The most history items the destination accepts (Codex only).
    pub item_cap: Option<u32>,
    pub counter: TokenCounter,
    pub source: CapacitySource,
}

impl TargetCapacity {
    /// `limit − overhead − first turn`.
    pub fn usable_tokens(&self) -> u64 {
        self.limit_tokens
            .saturating_sub(self.overhead_tokens)
            .saturating_sub(self.first_turn_tokens)
    }
}

/// How much of the usable window a fit may fill.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct FitPolicy {
    /// A share of the usable window, in (0, 1].
    pub fill: f64,
    /// An explicit budget; the smaller of it and the usable window wins.
    pub budget_tokens: Option<u64>,
}

impl Default for FitPolicy {
    fn default() -> Self {
        Self {
            fill: FILL_DEFAULT,
            budget_tokens: None,
        }
    }
}

/// Why no budget could be computed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BudgetError {
    #[error("the destination has {usable} usable tokens, fewer than {minimum}")]
    TooSmall { usable: u64, minimum: u64 },
    #[error("the fill share must be greater than 0 and at most 1")]
    InvalidFill,
}

impl FitPolicy {
    /// `min(usable, budget_tokens ?? floor(usable × fill))`, at most
    /// [`MAX_BUDGET_TOKENS`].
    pub fn budget(&self, capacity: &TargetCapacity) -> Result<u64, BudgetError> {
        if !(self.fill > 0.0 && self.fill <= 1.0) {
            return Err(BudgetError::InvalidFill);
        }
        let usable = capacity.usable_tokens();
        if usable < MIN_USABLE_TOKENS {
            return Err(BudgetError::TooSmall {
                usable,
                minimum: MIN_USABLE_TOKENS,
            });
        }
        let filled = match self.budget_tokens {
            Some(tokens) => tokens,
            // Exact for any usable window below 2^53 tokens.
            None => (usable as f64 * self.fill).floor() as u64,
        };
        Ok(filled.min(usable).min(MAX_BUDGET_TOKENS))
    }
}

/// How a fit placed the anchor (the newest turn).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnchorTier {
    /// The request was clipped; the plan is over budget.
    PromptOnlyClipped,
    PromptOnly,
    Minimal,
    Tight,
    Full,
}

/// What a fit kept, in counts only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FitOutcome {
    /// Everything as stored.
    Verbatim,
    /// Everything, with tool outputs shortened.
    AllFull,
    Tiered {
        anchor: AnchorTier,
        full_turns: u32,
        conversation_turns: u32,
        elided_turns: u32,
        summary_tokens: u64,
        over_budget: bool,
    },
}

/// A fit's budget and outcome, as reports show it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FitSummary {
    pub budget_tokens: u64,
    pub estimated_tokens: u64,
    pub counter: TokenCounter,
    pub outcome: FitOutcome,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quip(limit: u64, overhead: u64) -> TargetCapacity {
        TargetCapacity {
            limit_tokens: limit,
            overhead_tokens: overhead,
            first_turn_tokens: QUIP_FIRST_TURN_TOKENS,
            item_cap: None,
            counter: TokenCounter::QuipConservative,
            source: CapacitySource::ChatCeiling,
        }
    }

    #[test]
    fn the_worked_quip_budget_matches_the_design() {
        let capacity = quip(138_240, 9_000);
        assert_eq!(capacity.usable_tokens(), 121_240);
        assert_eq!(FitPolicy::default().budget(&capacity), Ok(60_620));
        let explicit = FitPolicy {
            budget_tokens: Some(500_000),
            ..FitPolicy::default()
        };
        assert_eq!(explicit.budget(&capacity), Ok(121_240));
        // A garbage limit cannot produce a budget that overflows later sums.
        assert_eq!(
            FitPolicy::default().budget(&quip(u64::MAX, 9_000)),
            Ok(MAX_BUDGET_TOKENS)
        );
    }

    #[test]
    fn small_destinations_and_bad_fills_are_refused() {
        assert_eq!(
            FitPolicy::default().budget(&quip(20_000, 9_000)),
            Err(BudgetError::TooSmall {
                usable: 3_000,
                minimum: MIN_USABLE_TOKENS
            })
        );
        let zero = FitPolicy {
            fill: 0.0,
            budget_tokens: None,
        };
        assert_eq!(
            zero.budget(&quip(138_240, 9_000)),
            Err(BudgetError::InvalidFill)
        );
    }
}
