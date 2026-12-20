//! Claude Code's model knobs from the effective environment (EP §4.2.6).
//!
//! Quip honours them when `[providers.claude] honor_claude_code_env` is true,
//! its default. A per-chat choice still wins over every knob.

use super::env::{ClaudeEnv, EnvSource};
use super::models::{ModelLimits, ResolvedClaudeModel, ThinkingStyle, family};

/// `CLAUDE_CODE_EFFORT_LEVEL`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "level")]
pub enum EffortKnob {
    /// `auto`: send no effort and let the model decide.
    Auto,
    /// A level, lower-cased. Whether the model offers it is checked by
    /// [`default_effort`].
    Level(String),
}

/// `CLAUDE_CODE_PROMPT_CACHE_TTL`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum CacheTtl {
    #[serde(rename = "5m")]
    FiveMinutes,
    #[serde(rename = "1h")]
    OneHour,
}

/// The knobs that shape a Claude request.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Knobs {
    pub effort: Option<(EffortKnob, EnvSource)>,
    /// `CLAUDE_CODE_MAX_OUTPUT_TOKENS`, when positive.
    pub max_output_tokens: Option<(u64, EnvSource)>,
    /// `false` when `DISABLE_PROMPT_CACHING` or the model family's
    /// `DISABLE_PROMPT_CACHING_<FAMILY>` is truthy.
    pub prompt_caching: bool,
    pub cache_ttl: Option<CacheTtl>,
    /// `CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY`: call the Models API on a
    /// gateway too.
    pub gateway_model_discovery: bool,
}

/// Reads the knobs for `model`. With `honor` false every knob keeps Quip's
/// default: no effort override, no output cap, caching on, the default TTL.
pub fn knobs(env: &ClaudeEnv, model: &ResolvedClaudeModel, honor: bool) -> Knobs {
    let mut knobs = Knobs {
        prompt_caching: true,
        ..Knobs::default()
    };
    if !honor {
        return knobs;
    }
    knobs.effort = env.get("CLAUDE_CODE_EFFORT_LEVEL").and_then(|value| {
        let level = value.value.trim().to_ascii_lowercase();
        let knob = match level.as_str() {
            "" => return None,
            "auto" => EffortKnob::Auto,
            _ => EffortKnob::Level(level),
        };
        Some((knob, value.source))
    });
    knobs.max_output_tokens = env
        .number("CLAUDE_CODE_MAX_OUTPUT_TOKENS")
        .filter(|(tokens, _)| *tokens > 0);
    let family_disabled = family(&model.id).is_some_and(|family| {
        env.is_truthy(&format!(
            "DISABLE_PROMPT_CACHING_{}",
            family.variable_suffix()
        ))
    });
    knobs.prompt_caching = !(env.is_truthy("DISABLE_PROMPT_CACHING") || family_disabled);
    knobs.cache_ttl = env.value("CLAUDE_CODE_PROMPT_CACHE_TTL").and_then(|value| {
        match value.trim().to_ascii_lowercase().as_str() {
            "5m" => Some(CacheTtl::FiveMinutes),
            "1h" => Some(CacheTtl::OneHour),
            _ => None,
        }
    });
    knobs.gateway_model_discovery = env.is_truthy("CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY");
    knobs
}

/// The effort a chat without its own choice uses. With `auto`, adaptive
/// models omit the effort and budget models use the table's default.
pub fn default_effort(limits: &ModelLimits, knobs: &Knobs) -> Option<&'static str> {
    if limits.efforts.is_empty() {
        return None;
    }
    match &knobs.effort {
        Some((EffortKnob::Auto, _)) => match limits.thinking {
            ThinkingStyle::Adaptive => None,
            ThinkingStyle::Budget => limits.default_effort,
        },
        Some((EffortKnob::Level(level), _)) => limits
            .efforts
            .iter()
            .copied()
            .find(|offered| offered == level)
            .or(limits.default_effort),
        None => limits.default_effort,
    }
}

/// The margin kept free under the API window for a request's output.
pub const REQUEST_OUTPUT_MARGIN: u64 = 1_024;
/// Below this request output limit the executor compacts first.
pub const MIN_REQUEST_OUTPUT: u64 = 4_096;

/// A model's output limit for listings (`ChatModel.output_tokens`): the
/// table's maximum, capped by `CLAUDE_CODE_MAX_OUTPUT_TOKENS`.
pub fn output_limit(limits: &ModelLimits, knobs: &Knobs) -> u64 {
    knobs
        .max_output_tokens
        .map_or(limits.max_output, |(cap, _)| cap.min(limits.max_output))
}

/// A request's `max_tokens` (EP §5.7): the output limit, capped so that the
/// estimate, the output and a 1,024-token margin fit the API window. A
/// result below [`MIN_REQUEST_OUTPUT`] means the executor compacts first.
pub fn request_max_tokens(output_limit: u64, api_window: u64, estimate: u64) -> u64 {
    output_limit.min(
        api_window
            .saturating_sub(estimate)
            .saturating_sub(REQUEST_OUTPUT_MARGIN),
    )
}
