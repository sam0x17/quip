//! What a Claude model supports, and the thinking a request asks for
//! (EP §5.2.3, §5.6.1).

use super::discovery::DiscoveredModel;
use crate::vision::claude_image_tier;
use quip_external_config::claude::{
    knobs::EffortKnob,
    models::{self, BUDGET_EFFORTS, ResolvedClaudeModel, ThinkingStyle},
};
use quip_types::ImageTier;

/// The efforts adaptive models can offer, in order.
pub const ADAPTIVE_LEVELS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

/// How a model takes thinking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThinkingSupport {
    /// `thinking.type = "adaptive"` with `output_config.effort`.
    Adaptive,
    /// `thinking.type = "enabled"` with a token budget (pre-4.6, Haiku 4.5).
    Budget,
    /// No thinking.
    None,
}

/// What one Claude model supports, from the Models API when it answered
/// and the fallback table otherwise.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelTraits {
    pub thinking: ThinkingSupport,
    /// The efforts offered. Empty for an adaptive model whose efforts are
    /// unknown: such a request sends no effort.
    pub efforts: Vec<String>,
    /// Claude Code's default effort for the model, if it has one.
    pub default_effort: Option<String>,
    /// The most output one request may ask for.
    pub max_output: u64,
    /// The API's input window, when known.
    pub api_window: Option<u64>,
    pub images: bool,
    pub image_tier: ImageTier,
    /// Whether requests may carry `context_management` with
    /// `clear_thinking_20251015`.
    pub context_management: bool,
    /// Whether the model is in the preserved-thinking set, so requests carry
    /// `thinking.block_binding`.
    pub preserved_thinking: bool,
}

impl ModelTraits {
    /// The fallback table's row (EP §5.6.1 item 3).
    pub fn from_table(model: &ResolvedClaudeModel) -> Self {
        let limits = models::limits(model);
        Self {
            thinking: match limits.thinking {
                ThinkingStyle::Adaptive => ThinkingSupport::Adaptive,
                ThinkingStyle::Budget => ThinkingSupport::Budget,
            },
            efforts: limits
                .efforts
                .iter()
                .map(|effort| (*effort).to_owned())
                .collect(),
            default_effort: limits.default_effort.map(str::to_owned),
            max_output: limits.max_output,
            api_window: limits.api_window,
            // Every Claude model the API serves takes images.
            images: true,
            image_tier: claude_image_tier(limits.image_tier),
            context_management: models::context_management(model),
            preserved_thinking: models::preserved_thinking(model),
        }
    }

    /// The table's row with what the Models API reported in place of its
    /// thinking, efforts, limits, images and context management (EP §5.6.1).
    /// Only what the listing states replaces the table: a capability subtree
    /// the entry leaves out keeps the table's value, and within a subtree
    /// that is present a missing leaf counts as unsupported. The default
    /// effort (when still offered), the image tier and the
    /// preserved-thinking set stay the table's.
    pub fn with_discovery(self, discovered: &DiscoveredModel) -> Self {
        let thinking = match discovered.thinking {
            None => self.thinking,
            Some(thinking) if thinking.adaptive => ThinkingSupport::Adaptive,
            Some(thinking) if thinking.budget => ThinkingSupport::Budget,
            Some(_) => ThinkingSupport::None,
        };
        let efforts: Vec<String> = match (thinking, &discovered.efforts) {
            (ThinkingSupport::Adaptive, Some(listed)) => ADAPTIVE_LEVELS
                .iter()
                .filter(|level| listed.iter().any(|effort| effort == *level))
                .map(|level| (*level).to_owned())
                .collect(),
            // No effort subtree: the table's efforts, if the table also
            // thinks adaptively.
            (ThinkingSupport::Adaptive, None) if self.thinking == ThinkingSupport::Adaptive => {
                self.efforts.clone()
            }
            (ThinkingSupport::Adaptive, None) => Vec::new(),
            (ThinkingSupport::Budget, _) => BUDGET_EFFORTS
                .iter()
                .map(|level| (*level).to_owned())
                .collect(),
            (ThinkingSupport::None, _) => Vec::new(),
        };
        let default_effort = self
            .default_effort
            .filter(|effort| efforts.iter().any(|offered| offered == effort));
        Self {
            thinking,
            efforts,
            default_effort,
            max_output: discovered.max_tokens.unwrap_or(self.max_output),
            api_window: discovered.max_input_tokens.or(self.api_window),
            images: discovered.image_input.unwrap_or(self.images),
            context_management: discovered.clear_thinking.unwrap_or(self.context_management),
            ..self
        }
    }

    /// The thinking a request asks for (EP §5.2.3): the chat's effort, then
    /// the `CLAUDE_CODE_EFFORT_LEVEL` knob (`None` when unset), then the
    /// model's default. With the knob at `auto` and no chat choice, an
    /// adaptive model gets no effort. Budget models take `off`, `low`,
    /// `medium` and `high`; a higher level asks for `high`'s budget. A level
    /// the model doesn't offer falls back to the next source.
    pub fn thinking(&self, chosen: Option<&str>, knob: Option<&EffortKnob>) -> Thinking {
        let offered = |level: &str| self.efforts.iter().any(|effort| effort == level);
        let knob_level = match knob {
            Some(EffortKnob::Level(level)) => Some(level.as_str()),
            Some(EffortKnob::Auto) | None => None,
        };
        match self.thinking {
            ThinkingSupport::None => Thinking::Off,
            ThinkingSupport::Adaptive => {
                if self.efforts.is_empty() {
                    return Thinking::Adaptive { effort: None };
                }
                if let Some(level) = chosen.filter(|level| offered(level)) {
                    return Thinking::Adaptive {
                        effort: Some(level.to_owned()),
                    };
                }
                if chosen.is_none() && matches!(knob, Some(EffortKnob::Auto)) {
                    return Thinking::Adaptive { effort: None };
                }
                let effort = knob_level
                    .filter(|level| offered(level))
                    .or(self
                        .default_effort
                        .as_deref()
                        .filter(|level| offered(level)))
                    .map(str::to_owned);
                Thinking::Adaptive { effort }
            }
            ThinkingSupport::Budget => {
                let level = chosen
                    .filter(|level| is_budget_level(level))
                    .or(knob_level.filter(|level| is_budget_level(level)))
                    .or(self.default_effort.as_deref())
                    .unwrap_or("high");
                match budget_tokens(level) {
                    Some(budget_tokens) => Thinking::Budget { budget_tokens },
                    None => Thinking::Off,
                }
            }
        }
    }
}

fn is_budget_level(level: &str) -> bool {
    matches!(level, "off" | "low" | "medium" | "high" | "xhigh" | "max")
}

/// The budget of a budget-thinking level; `None` for `off`.
pub fn budget_tokens(level: &str) -> Option<u64> {
    match level {
        "off" => None,
        "low" => Some(4_096),
        "medium" => Some(10_000),
        _ => Some(20_000),
    }
}

/// How a request asks for thinking.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Thinking {
    /// No `thinking` field.
    Off,
    /// `thinking.type = "adaptive"`, with `output_config.effort` when set.
    Adaptive { effort: Option<String> },
    /// `thinking.type = "enabled"` with this budget, capped at
    /// `max_tokens - 1` when the request is built.
    Budget { budget_tokens: u64 },
}

/// What `thinking.display` asks for (`[providers.claude] thinking_display`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThinkingDisplay {
    /// Readable summarized thinking, which the TUI renders.
    #[default]
    Summarized,
    /// Claude Code's choice: no thinking text, signatures only.
    Omitted,
}

impl ThinkingDisplay {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Summarized => "summarized",
            Self::Omitted => "omitted",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::anthropic::discovery::DiscoveredThinking;
    use quip_external_config::claude::models::ModelSource;

    fn table(id: &str) -> ModelTraits {
        ModelTraits::from_table(&ResolvedClaudeModel {
            id: id.into(),
            alias_of: None,
            one_m: false,
            source: ModelSource::Requested,
        })
    }

    #[test]
    fn discovery_replaces_the_tables_capabilities_and_limits() {
        let discovered = DiscoveredModel {
            id: "claude-opus-5-5".into(),
            max_input_tokens: Some(500_000),
            max_tokens: Some(64_000),
            thinking: Some(DiscoveredThinking {
                adaptive: true,
                budget: false,
            }),
            // Listed out of order and without `medium`, the table's default.
            efforts: Some(vec!["max".into(), "low".into(), "high".into()]),
            image_input: Some(false),
            clear_thinking: Some(false),
            ..DiscoveredModel::default()
        };
        let traits = table("claude-opus-5-5").with_discovery(&discovered);
        assert_eq!(traits.thinking, ThinkingSupport::Adaptive);
        assert_eq!(traits.efforts, ["low", "high", "max"]);
        assert_eq!(traits.default_effort, None);
        assert_eq!(traits.max_output, 64_000);
        assert_eq!(traits.api_window, Some(500_000));
        assert!(!traits.images);
        assert!(!traits.context_management);
        // The table keeps the tier and the preserved-thinking set.
        assert_eq!(traits.image_tier, ImageTier::AnthropicHighRes);
        assert!(traits.preserved_thinking);
        assert_eq!(
            traits.thinking(None, None),
            Thinking::Adaptive { effort: None }
        );

        // An unknown model the listing describes: budget thinking, its limits.
        let budget = table("gateway-model").with_discovery(&DiscoveredModel {
            id: "gateway-model".into(),
            max_input_tokens: Some(200_000),
            thinking: Some(DiscoveredThinking {
                adaptive: false,
                budget: true,
            }),
            clear_thinking: Some(true),
            image_input: Some(true),
            ..DiscoveredModel::default()
        });
        assert_eq!(budget.thinking, ThinkingSupport::Budget);
        assert_eq!(budget.efforts, BUDGET_EFFORTS);
        assert_eq!(budget.api_window, Some(200_000));
        assert_eq!(budget.max_output, table("gateway-model").max_output);
        assert!(budget.context_management);

        // A thinking subtree that lists no type: no thinking at all.
        let none = table("claude-haiku-4-5").with_discovery(&DiscoveredModel {
            id: "claude-haiku-4-5".into(),
            thinking: Some(DiscoveredThinking::default()),
            ..DiscoveredModel::default()
        });
        assert_eq!(none.thinking, ThinkingSupport::None);
        assert!(none.efforts.is_empty());
        assert_eq!(none.thinking(Some("high"), None), Thinking::Off);
        assert_eq!(none.api_window, Some(200_000));
    }

    #[test]
    fn a_listing_without_capabilities_keeps_the_table() {
        // An OpenAI-shaped or pre-capabilities entry, as a gateway answers:
        // only its id (and maybe its limits) are known.
        for id in [
            "claude-opus-5-5",
            "claude-opus-4-8",
            "claude-haiku-4-5",
            "gateway-model",
        ] {
            let bare = DiscoveredModel {
                id: id.into(),
                ..DiscoveredModel::default()
            };
            assert_eq!(table(id).with_discovery(&bare), table(id), "{id}");
        }
        let opus = table("claude-opus-5-5").with_discovery(&DiscoveredModel {
            id: "claude-opus-5-5".into(),
            max_input_tokens: Some(1_000_000),
            ..DiscoveredModel::default()
        });
        assert_eq!(opus.thinking, ThinkingSupport::Adaptive);
        assert!(opus.images && opus.context_management);
        assert_eq!(opus.efforts, table("claude-opus-5-5").efforts);
        assert_eq!(
            opus.thinking(None, None),
            Thinking::Adaptive {
                effort: Some("medium".into())
            }
        );
        // Adaptive thinking without an effort subtree keeps the table's
        // efforts; a budget table row turned adaptive offers none.
        let adaptive = DiscoveredModel {
            id: "x".into(),
            thinking: Some(DiscoveredThinking {
                adaptive: true,
                budget: false,
            }),
            ..DiscoveredModel::default()
        };
        assert_eq!(
            table("claude-opus-5-5").with_discovery(&adaptive).efforts,
            table("claude-opus-5-5").efforts
        );
        assert!(
            table("claude-haiku-4-5")
                .with_discovery(&adaptive)
                .efforts
                .is_empty()
        );
    }
}
