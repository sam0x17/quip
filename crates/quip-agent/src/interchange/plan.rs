//! The fit planner: which turns a destination receives, and how.
//!
//! The planner is pure and deterministic. A renderer reports, for each turn,
//! what it costs at each tier ([`TurnCosts`]); the planner picks a plan
//! within the budget:
//!
//! 1. Everything as stored ([`Plan::Verbatim`]) or with outputs shortened
//!    ([`Plan::AllFull`]) when that fits and nothing is unmaterialized.
//! 2. Otherwise the summary reservation `S = clamp(B / 5, 2,000, 24,000)`
//!    is fixed first, and the anchor (the newest turn) gets the best tier
//!    that fits beside it. When even the request alone does not fit beside
//!    `S`, the summary is squeezed down to what remains (never below
//!    [`SUMMARY_MIN`]); when it does not fit beside [`SUMMARY_MIN`], the
//!    request is clipped and the plan is over budget.
//! 3. The room left for older turns is split into two independent pools:
//!    [`FULL_SHARE`] for turns shown in full, newest first, and the rest for
//!    the next older turns shown without tool activity. Everything older is
//!    elided into the summary's index. Neither pool spills into the other,
//!    which keeps the plan monotone in the budget.
//! 4. With an item cap, the oldest full turn is demoted to the conversation
//!    tier, then the oldest conversation turn is elided, until the items fit.
//!
//! A tiered plan also pays a fixed overhead for the notes and wrappers around
//! its parts ([`PlanInput::tiered_overhead`]), taken off the budget before
//! step 2. A destination that keeps everything from one node on
//! ([`PlanInput::contiguous`], a Quip chat) can only show older turns in full
//! when the anchor is shown in full too: anything kept before a shortened
//! anchor would keep the whole anchor with it.

use quip_types::AnchorTier;
use std::ops::Range;

pub const SUMMARY_MIN: u64 = 2_000;
pub const SUMMARY_CAP: u64 = 24_000;
/// Share of the summary an earlier summary may take.
pub const PRIOR_SHARE_PERCENT: u64 = 35;
/// Share of the room for older turns that full turns may take, in percent.
pub const FULL_SHARE: u64 = 60;
/// Items kept free under an item cap.
pub const ITEM_RESERVE: u64 = 64;

/// One turn's cost and item count at each tier. [`TurnCosts::normalized`]
/// makes costs monotone, so a lower tier never costs more than a higher one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TurnCosts {
    pub verbatim: u64,
    pub full: u64,
    pub tight: u64,
    pub minimal: u64,
    pub prompt_only: u64,
    /// The part of `prompt_only` that is not the request itself.
    pub prompt_only_rest: u64,
    pub conversation: u64,
    pub items_verbatim: u64,
    pub items_full: u64,
    pub items_tight: u64,
    pub items_minimal: u64,
    pub items_prompt_only: u64,
    pub items_conversation: u64,
}

impl TurnCosts {
    pub fn normalized(mut self) -> Self {
        self.full = self.full.min(self.verbatim);
        self.tight = self.tight.min(self.full);
        self.minimal = self.minimal.min(self.tight);
        self.prompt_only = self.prompt_only.min(self.minimal);
        self.prompt_only_rest = self.prompt_only_rest.min(self.prompt_only);
        self.conversation = self.conversation.min(self.full);
        self.items_full = self.items_full.min(self.items_verbatim);
        self.items_tight = self.items_tight.min(self.items_full);
        self.items_minimal = self.items_minimal.min(self.items_tight);
        self.items_prompt_only = self.items_prompt_only.min(self.items_minimal);
        self.items_conversation = self.items_conversation.min(self.items_full);
        self
    }

    fn anchor(&self, tier: AnchorTier) -> (u64, u64) {
        match tier {
            AnchorTier::Full => (self.full, self.items_full),
            AnchorTier::Tight => (self.tight, self.items_tight),
            AnchorTier::Minimal => (self.minimal, self.items_minimal),
            AnchorTier::PromptOnly | AnchorTier::PromptOnlyClipped => {
                (self.prompt_only, self.items_prompt_only)
            }
        }
    }
}

/// What the planner fits.
#[derive(Clone, Copy, Debug)]
pub struct PlanInput<'a> {
    /// Normalized costs, oldest turn first; the last is the anchor.
    pub turns: &'a [TurnCosts],
    /// The cost of the source's own summary, when shown as is.
    pub prior_tokens: u64,
    /// Tokens an untiered plan keeps besides the turns and the prior
    /// summary, such as a notice kept as is.
    pub untiered_overhead: u64,
    /// Some turns exist only as index lines.
    pub unmaterialized: bool,
    pub budget: u64,
    pub item_cap: Option<u64>,
    /// Tokens a tiered plan costs besides its turns and summary: the notes
    /// and wrappers around them. Untiered plans pay none of it.
    pub tiered_overhead: u64,
    /// Kept turns run contiguously up to the head, so no turn is shown in
    /// full unless the anchor is: all room for older turns then goes to the
    /// conversation tier.
    pub contiguous: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Plan {
    Verbatim,
    AllFull,
    Tiered(TieredPlan),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TieredPlan {
    /// The anchor's index, or `None` when there are no turns.
    pub anchor: Option<usize>,
    pub anchor_tier: AnchorTier,
    /// Turns shown in full, contiguous and just before the anchor.
    pub full: Range<usize>,
    /// Turns shown without tool activity, just before `full`.
    pub conversation: Range<usize>,
    /// Turns listed in the index: `0..conversation.start`.
    pub elided: Range<usize>,
    /// The summary block's budget; zero when no block is needed.
    pub summary_budget: u64,
    /// For a clipped request, the tokens its text may keep.
    pub max_prompt_tokens: Option<u64>,
    pub over_budget: bool,
    /// The anchor alone exceeds the item cap.
    pub items_over_cap: bool,
}

impl Plan {
    /// The anchor tier rank and kept turn count, for comparing plans.
    pub fn rank(&self, turns: usize) -> (u8, usize, usize) {
        match self {
            Self::Verbatim => (6, turns, turns),
            Self::AllFull => (5, turns, turns),
            Self::Tiered(plan) => (
                plan.anchor_tier as u8,
                plan.full.len() + plan.conversation.len() + usize::from(plan.anchor.is_some()),
                plan.full.len(),
            ),
        }
    }
}

/// `floor(value × percent / 100)` without overflow for any `u64`.
pub fn share(value: u64, percent: u64) -> u64 {
    let scaled = u128::from(value) * u128::from(percent) / 100;
    u64::try_from(scaled).unwrap_or(u64::MAX)
}

fn saturating_sum(values: impl Iterator<Item = u64>) -> u64 {
    values.fold(0_u64, u64::saturating_add)
}

/// The summary block's share of a budget.
pub(crate) fn summary_reserve(budget: u64) -> u64 {
    (budget / 5).clamp(SUMMARY_MIN, SUMMARY_CAP)
}

/// Picks a plan for `input`.
pub fn plan(input: &PlanInput<'_>) -> Plan {
    let turns = input.turns;
    let budget = input.budget;
    // Untiered plans leave the same headroom under an item cap as tiered ones.
    let fits_items = |items: u64| {
        input
            .item_cap
            .is_none_or(|cap| items.saturating_add(ITEM_RESERVE) <= cap)
    };
    if !input.unmaterialized && !turns.is_empty() {
        let kept = input.prior_tokens.saturating_add(input.untiered_overhead);
        let verbatim = saturating_sum(turns.iter().map(|turn| turn.verbatim));
        let items = saturating_sum(turns.iter().map(|turn| turn.items_verbatim));
        if verbatim.saturating_add(kept) <= budget && fits_items(items) {
            return Plan::Verbatim;
        }
        let full = saturating_sum(turns.iter().map(|turn| turn.full));
        let items = saturating_sum(turns.iter().map(|turn| turn.items_full));
        if full.saturating_add(kept) <= budget && fits_items(items) {
            return Plan::AllFull;
        }
    }
    // Everything below is tiered and pays the overhead first.
    let budget = budget.saturating_sub(input.tiered_overhead);
    let Some(anchor) = turns.len().checked_sub(1) else {
        let needed = input.unmaterialized || input.prior_tokens > 0;
        return Plan::Tiered(TieredPlan {
            anchor: None,
            anchor_tier: AnchorTier::Full,
            full: 0..0,
            conversation: 0..0,
            elided: 0..0,
            summary_budget: if needed { summary_reserve(budget) } else { 0 },
            max_prompt_tokens: None,
            over_budget: needed && summary_reserve(budget) > budget,
            items_over_cap: false,
        });
    };
    let costs = turns[anchor];
    let mut summary = summary_reserve(budget);
    let mut over_budget = false;
    let mut max_prompt_tokens = None;
    let tier = [
        AnchorTier::Full,
        AnchorTier::Tight,
        AnchorTier::Minimal,
        AnchorTier::PromptOnly,
    ]
    .into_iter()
    .find(|tier| costs.anchor(*tier).0.saturating_add(summary) <= budget);
    let anchor_tier = match tier {
        Some(tier) => tier,
        None if costs.prompt_only.saturating_add(SUMMARY_MIN) <= budget => {
            // Squeezed: the request fits only beside a smaller summary.
            summary = budget - costs.prompt_only;
            AnchorTier::PromptOnly
        }
        None => {
            summary = SUMMARY_MIN;
            over_budget = true;
            max_prompt_tokens = Some(
                budget
                    .saturating_sub(summary)
                    .saturating_sub(costs.prompt_only_rest)
                    .max(budget / 2),
            );
            AnchorTier::PromptOnlyClipped
        }
    };
    let (anchor_cost, anchor_items) = costs.anchor(anchor_tier);
    let room = budget.saturating_sub(summary.saturating_add(anchor_cost));
    // Beside a shortened anchor, no turn is kept in full, not even one that
    // costs nothing.
    let shortened = input.contiguous && anchor_tier != AnchorTier::Full;
    let full_pool = if shortened {
        0
    } else {
        share(room, FULL_SHARE)
    };
    let conversation_pool = room - full_pool;
    let mut full_start = anchor;
    let mut spent = 0_u64;
    while !shortened && full_start > 0 {
        let next = spent.saturating_add(turns[full_start - 1].full);
        if next > full_pool {
            break;
        }
        spent = next;
        full_start -= 1;
    }
    let mut conversation_start = full_start;
    let mut spent = 0_u64;
    while conversation_start > 0 {
        let next = spent.saturating_add(turns[conversation_start - 1].conversation);
        if next > conversation_pool {
            break;
        }
        spent = next;
        conversation_start -= 1;
    }
    let mut items_over_cap = false;
    if let Some(cap) = input.item_cap {
        let items = |full_start: usize, conversation_start: usize| -> u64 {
            saturating_sum(
                std::iter::once(anchor_items)
                    .chain(turns[full_start..anchor].iter().map(|turn| turn.items_full))
                    .chain(
                        turns[conversation_start..full_start]
                            .iter()
                            .map(|turn| turn.items_conversation),
                    ),
            )
        };
        while items(full_start, conversation_start).saturating_add(ITEM_RESERVE) > cap {
            if full_start < anchor {
                full_start += 1;
            } else if conversation_start < full_start {
                conversation_start += 1;
            } else {
                items_over_cap = true;
                break;
            }
        }
    }
    let elided = 0..conversation_start;
    if elided.is_empty() && !input.unmaterialized && input.prior_tokens == 0 {
        summary = 0;
    }
    Plan::Tiered(TieredPlan {
        anchor: Some(anchor),
        anchor_tier,
        full: full_start..anchor,
        conversation: conversation_start..full_start,
        elided,
        summary_budget: summary,
        max_prompt_tokens,
        over_budget,
        items_over_cap,
    })
}

/// The tokens a plan uses at most: kept turns at their tiers plus the
/// summary budget and the tiered overhead (or the prior summary and the
/// untiered overhead for the untiered plans).
pub fn plan_cost(plan: &Plan, input: &PlanInput<'_>) -> u64 {
    let turns = input.turns;
    let kept = input.prior_tokens.saturating_add(input.untiered_overhead);
    match plan {
        Plan::Verbatim => kept.saturating_add(saturating_sum(turns.iter().map(|t| t.verbatim))),
        Plan::AllFull => kept.saturating_add(saturating_sum(turns.iter().map(|t| t.full))),
        Plan::Tiered(tiered) => {
            let anchor = tiered
                .anchor
                .map_or(0, |index| turns[index].anchor(tiered.anchor_tier).0);
            saturating_sum(
                [anchor, tiered.summary_budget, input.tiered_overhead]
                    .into_iter()
                    .chain(turns[tiered.full.clone()].iter().map(|t| t.full))
                    .chain(
                        turns[tiered.conversation.clone()]
                            .iter()
                            .map(|t| t.conversation),
                    ),
            )
        }
    }
}

/// The items a plan sends.
pub fn plan_items(plan: &Plan, input: &PlanInput<'_>) -> u64 {
    let turns = input.turns;
    match plan {
        Plan::Verbatim => saturating_sum(turns.iter().map(|t| t.items_verbatim)),
        Plan::AllFull => saturating_sum(turns.iter().map(|t| t.items_full)),
        Plan::Tiered(tiered) => {
            let anchor = tiered
                .anchor
                .map_or(0, |index| turns[index].anchor(tiered.anchor_tier).1);
            saturating_sum(
                std::iter::once(anchor)
                    .chain(turns[tiered.full.clone()].iter().map(|t| t.items_full))
                    .chain(
                        turns[tiered.conversation.clone()]
                            .iter()
                            .map(|t| t.items_conversation),
                    ),
            )
        }
    }
}
