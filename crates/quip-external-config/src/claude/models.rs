//! Claude model selection, aliases, `availableModels` and the fallback
//! table.
//!
//! The alias table matched Claude Code 2.1.340 and resolves identically on
//! 2.1.341. A test pins it to [`TESTED_CLAUDE_VERSION`], so changing the
//! fake CLI's version forces a review of the table.

use super::env::{ClaudeEnv, EnvSource};
use super::settings::{ClaudeLayerKind, ClaudeSettings};
use crate::{Notice, guidance};

/// The Claude Code version the alias and window tables were checked against.
pub const TESTED_CLAUDE_VERSION: &str = "2.1.341";

/// First-party aliases, used when `ANTHROPIC_DEFAULT_<ALIAS>_MODEL` is unset.
pub const ALIASES: [(&str, &str); 5] = [
    ("default", "claude-opus-5-5"),
    ("opus", "claude-opus-5-5"),
    ("fable", "claude-fable-5-2"),
    ("sonnet", "claude-sonnet-5-5"),
    ("haiku", "claude-haiku-5-5"),
];

/// The suffix that selects the 1M window for models that default to 200K.
pub const ONE_M_SUFFIX: &str = "[1m]";

/// Where the selected model came from, in Claude Code's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "from")]
pub enum ModelSource {
    /// An explicit `--model`.
    Requested,
    /// `ANTHROPIC_MODEL` in the effective environment.
    AnthropicModel(EnvSource),
    /// The highest settings layer's `model`.
    Setting(ClaudeLayerKind),
    /// `ANTHROPIC_DEFAULT_MODEL` in the effective environment.
    AnthropicDefaultModel(EnvSource),
    /// The `default` alias.
    Default,
}

/// A selected model with aliases resolved and `[1m]` stripped.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ResolvedClaudeModel {
    /// The wire id, without `[1m]`.
    pub id: String,
    /// The alias the selection named, if any (`opusplan` is reported as is).
    pub alias_of: Option<String>,
    /// Whether `[1m]` was present on the selection or the alias target.
    pub one_m: bool,
    pub source: ModelSource,
}

/// Selects the model Claude Code would use: `requested`, then the effective
/// `ANTHROPIC_MODEL`, then the highest layer's `model`, then the effective
/// `ANTHROPIC_DEFAULT_MODEL`, then `default`.
pub fn resolve_model(
    requested: Option<&str>,
    env: &ClaudeEnv,
    settings: &ClaudeSettings,
) -> ResolvedClaudeModel {
    let non_empty = |value: &str| !value.trim().is_empty();
    let (selection, source) = if let Some(model) = requested.filter(|model| non_empty(model)) {
        (model.trim().to_owned(), ModelSource::Requested)
    } else if let Some(value) = env.get("ANTHROPIC_MODEL") {
        (
            value.value.trim().to_owned(),
            ModelSource::AnthropicModel(value.source),
        )
    } else if let Some((model, layer)) = settings.model().filter(|(model, _)| non_empty(model)) {
        (model.trim().to_owned(), ModelSource::Setting(layer))
    } else if let Some(value) = env.get("ANTHROPIC_DEFAULT_MODEL") {
        (
            value.value.trim().to_owned(),
            ModelSource::AnthropicDefaultModel(value.source),
        )
    } else {
        ("default".to_owned(), ModelSource::Default)
    };
    let (id, alias_of, one_m) = resolve_alias(&selection, env);
    ResolvedClaudeModel {
        id,
        alias_of,
        one_m,
        source,
    }
}

/// Resolves an alias through `ANTHROPIC_DEFAULT_<ALIAS>_MODEL` or the table
/// and strips `[1m]`. Returns `(id, alias, one_m)`. Non-alias ids pass
/// through with only the suffix removed.
pub fn resolve_alias(selection: &str, env: &ClaudeEnv) -> (String, Option<String>, bool) {
    let (name, mut one_m) = strip_one_m(selection.trim());
    let lower = name.to_ascii_lowercase();
    let alias = match lower.as_str() {
        "opusplan" => Some("opus"),
        "default" | "opus" | "sonnet" | "haiku" | "fable" => Some(lower.as_str()),
        _ => None,
    };
    let Some(target) = alias else {
        return (name.to_owned(), None, one_m);
    };
    // `default` follows the opus mapping; Claude Code has no separate variable.
    let variable = match target {
        "default" | "opus" => "ANTHROPIC_DEFAULT_OPUS_MODEL",
        "sonnet" => "ANTHROPIC_DEFAULT_SONNET_MODEL",
        "haiku" => "ANTHROPIC_DEFAULT_HAIKU_MODEL",
        _ => "ANTHROPIC_DEFAULT_FABLE_MODEL",
    };
    let id = match env
        .value(variable)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(mapped) => {
            let (mapped, mapped_one_m) = strip_one_m(mapped);
            one_m |= mapped_one_m;
            mapped.to_owned()
        }
        None => ALIASES
            .iter()
            .find(|(alias, _)| *alias == target)
            .map(|(_, id)| (*id).to_owned())
            .unwrap_or_default(),
    };
    (id, Some(lower), one_m)
}

fn strip_one_m(selection: &str) -> (&str, bool) {
    let length = selection.len();
    if length >= ONE_M_SUFFIX.len()
        && selection.is_char_boundary(length - ONE_M_SUFFIX.len())
        && selection[length - ONE_M_SUFFIX.len()..].eq_ignore_ascii_case(ONE_M_SUFFIX)
    {
        (selection[..length - ONE_M_SUFFIX.len()].trim_end(), true)
    } else {
        (selection, false)
    }
}

/// A model's API context window from the table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiWindow {
    Known(u64),
    /// Not in the table: Claude Code uses `CLAUDE_CODE_MAX_CONTEXT_TOKENS` or
    /// 200K.
    Unknown,
}

pub const ONE_MILLION: u64 = 1_000_000;
pub const TWO_HUNDRED_K: u64 = 200_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Family {
    Opus,
    Sonnet,
    Haiku,
    Fable,
    Mythos,
}

impl Family {
    /// The family's suffix in `DISABLE_PROMPT_CACHING_<FAMILY>`.
    pub(crate) fn variable_suffix(self) -> &'static str {
        match self {
            Self::Opus => "OPUS",
            Self::Sonnet => "SONNET",
            Self::Haiku => "HAIKU",
            Self::Fable => "FABLE",
            Self::Mythos => "MYTHOS",
        }
    }
}

/// The family of a model id the table knows the shape of.
pub(crate) fn family(id: &str) -> Option<Family> {
    parse_model_id(id).map(|(family, _, _)| family)
}

/// The table's API window for a resolved model.
///
/// | Models | Window |
/// | --- | --- |
/// | Fable 5.x, Mythos 5.x, Opus 5.x, Opus 4.7-4.8, Sonnet 5.x, Haiku 5.5 and later | 1M |
/// | Opus 4.6, Sonnet 4.6 | 200K, or 1M with `[1m]` |
/// | Haiku 4.5 | 200K |
/// | anything else | unknown |
pub fn api_window(model: &ResolvedClaudeModel) -> ApiWindow {
    let Some((family, major, minor)) = parse_model_id(&model.id) else {
        return ApiWindow::Unknown;
    };
    let version = (major, minor.unwrap_or(0));
    let window = match family {
        Family::Fable | Family::Mythos if major >= 5 => ONE_MILLION,
        Family::Opus if version >= (4, 7) => ONE_MILLION,
        Family::Sonnet if major >= 5 => ONE_MILLION,
        Family::Haiku if version >= (5, 5) => ONE_MILLION,
        Family::Opus | Family::Sonnet if version == (4, 6) => {
            if model.one_m {
                ONE_MILLION
            } else {
                TWO_HUNDRED_K
            }
        }
        Family::Haiku if version == (4, 5) => TWO_HUNDRED_K,
        _ => return ApiWindow::Unknown,
    };
    ApiWindow::Known(window)
}

/// Parses `claude-<family>-<major>[-<minor>]` with an optional date,
/// Bedrock or Vertex suffix, and an optional `claude/` or provider prefix.
fn parse_model_id(id: &str) -> Option<(Family, u32, Option<u32>)> {
    let lower = id.trim().to_ascii_lowercase();
    let start = lower.find("claude-")?;
    let rest = &lower[start + "claude-".len()..];
    let (family, rest) = [
        ("opus-", Family::Opus),
        ("sonnet-", Family::Sonnet),
        ("haiku-", Family::Haiku),
        ("fable-", Family::Fable),
        ("mythos-", Family::Mythos),
    ]
    .iter()
    .find_map(|(prefix, family)| rest.strip_prefix(prefix).map(|rest| (*family, rest)))?;
    let major_end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    if major_end == 0 || major_end > 3 {
        return None;
    }
    let major = rest[..major_end].parse().ok()?;
    let rest = &rest[major_end..];
    let at_end = |tail: &str| tail.is_empty() || tail.starts_with(['-', '@', ':', '[']);
    if at_end(rest) && !rest.starts_with('-') {
        return Some((family, major, None));
    }
    // A one- or two-digit minor version; an eight-digit date is not one.
    if let Some(tail) = rest.strip_prefix(['-', '.']) {
        let minor_end = tail
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(tail.len());
        if (1..=2).contains(&minor_end) && at_end(&tail[minor_end..]) {
            return Some((family, major, tail[..minor_end].parse().ok()));
        }
        if at_end(rest) {
            return Some((family, major, None));
        }
    }
    None
}

/// How many image tokens a model charges (EP §5.6.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageTier {
    /// 1568 px, at most 1,568 tokens per image.
    Standard,
    /// 2576 px, at most 4,784 tokens per image (Claude 4.7 and later).
    HighRes,
}

/// How a model takes reasoning effort.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingStyle {
    /// Adaptive thinking with `output_config.effort`.
    Adaptive,
    /// `thinking.type = "enabled"` with a token budget per effort.
    Budget,
}

/// The efforts of adaptive models from Opus 4.7 on.
pub const ADAPTIVE_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
/// The efforts of Opus 4.6 and Sonnet 4.6.
pub const ADAPTIVE_EFFORTS_4_6: &[&str] = &["low", "medium", "high", "max"];
/// The efforts of budget-thinking models.
pub const BUDGET_EFFORTS: &[&str] = &["off", "low", "medium", "high"];

/// Claude Code's output assumption for ids it does not know.
pub const UNKNOWN_MAX_OUTPUT: u64 = 32_000;

/// One row of the fallback table, used when the Models API gives nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ModelLimits {
    /// The API window, `None` for an id the table does not know.
    pub api_window: Option<u64>,
    pub max_output: u64,
    /// The efforts offered. Empty for unknown ids: adaptive, no effort.
    pub efforts: &'static [&'static str],
    /// Claude Code's default effort for the model.
    pub default_effort: Option<&'static str>,
    pub thinking: ThinkingStyle,
    pub image_tier: ImageTier,
}

/// The fallback table (EP §5.6.1):
///
/// | Models | Window | Output | Efforts | Images |
/// | --- | --- | --- | --- | --- |
/// | Fable 5.x, Mythos 5.x, Opus 5.x, Opus 4.7-4.8, Sonnet 5.x, Haiku 5.5 | 1M | 128K | low to max, with xhigh | high-res |
/// | Opus 4.6, Sonnet 4.6 | 200K, or 1M with `[1m]` | 128K | low, medium, high, max | standard |
/// | Haiku 4.5 | 200K | 64K | off, low, medium, high (budget) | standard |
/// | unknown | `None` | 32K | none | high-res |
///
/// The default effort is Claude Code's: `medium` for Fable 5.2, Opus 5.5,
/// Sonnet 5.5 and Haiku 5.5, `xhigh` for Opus 4.7, `high` otherwise.
pub fn limits(model: &ResolvedClaudeModel) -> ModelLimits {
    let unknown = ModelLimits {
        api_window: None,
        max_output: UNKNOWN_MAX_OUTPUT,
        efforts: &[],
        default_effort: None,
        thinking: ThinkingStyle::Adaptive,
        // The larger count is the safe bound for a model the table does not
        // know (interchange S9).
        image_tier: ImageTier::HighRes,
    };
    let ApiWindow::Known(window) = api_window(model) else {
        return unknown;
    };
    let Some((family, major, minor)) = parse_model_id(&model.id) else {
        return unknown;
    };
    let version = (major, minor.unwrap_or(0));
    if family == Family::Haiku && version == (4, 5) {
        return ModelLimits {
            api_window: Some(window),
            max_output: 64_000,
            efforts: BUDGET_EFFORTS,
            default_effort: Some("high"),
            thinking: ThinkingStyle::Budget,
            image_tier: ImageTier::Standard,
        };
    }
    let current = version >= (4, 7);
    let default_effort = match (family, version) {
        (Family::Fable, (5, 2))
        | (Family::Opus, (5, 5))
        | (Family::Sonnet, (5, 5))
        | (Family::Haiku, (5, 5)) => "medium",
        (Family::Opus, (4, 7)) => "xhigh",
        _ => "high",
    };
    ModelLimits {
        api_window: Some(window),
        max_output: 128_000,
        efforts: if current {
            ADAPTIVE_EFFORTS
        } else {
            ADAPTIVE_EFFORTS_4_6
        },
        default_effort: Some(default_effort),
        thinking: ThinkingStyle::Adaptive,
        image_tier: if current {
            ImageTier::HighRes
        } else {
            ImageTier::Standard
        },
    }
}

/// Whether a model is in the preserved-thinking set (EP §5.4.3), whose
/// requests carry `thinking.block_binding` with the binding-controls beta:
/// Fable 5.x, Mythos 5.x, and Opus, Sonnet and Haiku from 5.5 on.
pub fn preserved_thinking(model: &ResolvedClaudeModel) -> bool {
    let Some((family, major, minor)) = parse_model_id(&model.id) else {
        return false;
    };
    let version = (major, minor.unwrap_or(0));
    match family {
        Family::Fable | Family::Mythos => major >= 5,
        Family::Opus | Family::Sonnet | Family::Haiku => version >= (5, 5),
    }
}

/// Whether the table lets a request carry `context_management` with
/// `clear_thinking_20251015` when the Models API says nothing: every model
/// the table knows, all of which think (EP §5.2.2) [A: not every row was
/// checked against the API].
pub fn context_management(model: &ResolvedClaudeModel) -> bool {
    limits(model).api_window.is_some()
}

/// The one tier table for counting a Claude model's images (EP §5.5,
/// interchange S9): high-res from Claude 4.7 on and for unknown models,
/// standard for Opus 4.6, Sonnet 4.6 and Haiku 4.5.
pub fn image_tier(model: &ResolvedClaudeModel) -> ImageTier {
    limits(model).image_tier
}

/// `availableModels` as Claude Code's model picker applies it: an entry
/// allows a model when it names the same alias or id, in any case and
/// without `[1m]`, or when it resolves to the same wire id (so `sonnet`
/// allows the id the alias maps to, and an id allows the aliases that map to
/// it).
pub fn is_available(model: &ResolvedClaudeModel, allowed: &[String], env: &ClaudeEnv) -> bool {
    allowed.iter().any(|entry| {
        let (id, alias, _) = resolve_alias(entry, env);
        id.eq_ignore_ascii_case(&model.id)
            || alias.is_some_and(|alias| model.alias_of.as_deref() == Some(alias.as_str()))
    })
}

/// A model after the managed `availableModels` check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Enforced {
    pub model: ResolvedClaudeModel,
    /// Set when the requested model was replaced.
    pub notice: Option<Notice>,
}

/// Enforces a managed `availableModels` on a route: a model outside it is
/// replaced by Claude Code's default selection when that is allowed, else
/// by the first entry. A user-layer list only filters listings
/// ([`filter_available`]) and is not enforced here.
pub fn enforce_available_models(
    requested: ResolvedClaudeModel,
    env: &ClaudeEnv,
    settings: &ClaudeSettings,
) -> Enforced {
    let Some(allowed) = settings
        .managed
        .as_ref()
        .and_then(|layer| layer.view.available_models.as_deref())
        .filter(|allowed| !allowed.is_empty())
    else {
        return Enforced {
            model: requested,
            notice: None,
        };
    };
    if is_available(&requested, allowed, env) {
        return Enforced {
            model: requested,
            notice: None,
        };
    }
    let default = resolve_model(None, env, settings);
    let model = if is_available(&default, allowed, env) {
        default
    } else {
        let (id, alias_of, one_m) = resolve_alias(&allowed[0], env);
        ResolvedClaudeModel {
            id,
            alias_of,
            one_m,
            source: ModelSource::Default,
        }
    };
    let notice = Notice {
        code: guidance::CLAUDE_MODEL_NOT_AVAILABLE.code,
        text: guidance::CLAUDE_MODEL_NOT_AVAILABLE.render(&[
            ("model", &super::settings::plain_label(&requested.id)),
            ("fallback", &super::settings::plain_label(&model.id)),
        ]),
    };
    Enforced {
        model,
        notice: Some(notice),
    }
}

/// Keeps the models the highest layer's `availableModels` allows.
pub fn filter_available(
    models: Vec<ResolvedClaudeModel>,
    env: &ClaudeEnv,
    settings: &ClaudeSettings,
) -> Vec<ResolvedClaudeModel> {
    match settings.available_models() {
        Some((allowed, _)) if !allowed.is_empty() => models
            .into_iter()
            .filter(|model| is_available(model, allowed, env))
            .collect(),
        _ => models,
    }
}

/// The models listed without discovery (EP §5.6.1 item 2): Claude Code's
/// default selection, the five aliases, `ANTHROPIC_CUSTOM_MODEL_OPTION` and
/// Quip's `[providers.claude] models`, without duplicate wire ids, filtered
/// by `availableModels`.
pub fn fallback_listing(
    env: &ClaudeEnv,
    settings: &ClaudeSettings,
    quip_models: &[String],
) -> Vec<ResolvedClaudeModel> {
    let mut models = vec![resolve_model(None, env, settings)];
    let extra = ["opus", "sonnet", "haiku", "fable"]
        .into_iter()
        .map(str::to_owned)
        .chain(
            env.value("ANTHROPIC_CUSTOM_MODEL_OPTION")
                .map(str::to_owned),
        )
        .chain(quip_models.iter().cloned());
    for selection in extra {
        let model = resolve_model(Some(&selection), env, settings);
        if !model.id.is_empty()
            && !models
                .iter()
                .any(|listed| listed.id == model.id && listed.one_m == model.one_m)
        {
            models.push(model);
        }
    }
    filter_available(models, env, settings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_ids_parse_with_dates_and_provider_affixes() {
        let cases = [
            ("claude-opus-5-5", Some((Family::Opus, 5, Some(5)))),
            ("claude/claude-opus-5-5", Some((Family::Opus, 5, Some(5)))),
            (
                "claude-haiku-4-5-20251001",
                Some((Family::Haiku, 4, Some(5))),
            ),
            (
                "us.anthropic.claude-sonnet-4-6-v1:0",
                Some((Family::Sonnet, 4, Some(6))),
            ),
            (
                "claude-sonnet-4-6@20260101",
                Some((Family::Sonnet, 4, Some(6))),
            ),
            ("claude-opus-4-20250514", Some((Family::Opus, 4, None))),
            ("claude-fable-5", Some((Family::Fable, 5, None))),
            ("claude-3-5-sonnet-20241022", None),
            ("gpt-5.5", None),
        ];
        for (id, expected) in cases {
            assert_eq!(parse_model_id(id), expected, "{id}");
        }
    }
}
