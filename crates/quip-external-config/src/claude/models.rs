//! Claude model selection, aliases and the context table.
//!
//! The alias table matched Claude Code 2.1.340. A test pins it to
//! [`TESTED_CLAUDE_VERSION`], so changing the fake CLI's version forces a
//! review of the table.

use super::env::{ClaudeEnv, EnvSource};
use super::settings::{ClaudeLayerKind, ClaudeSettings};

/// The Claude Code version the alias and window tables were checked against.
pub const TESTED_CLAUDE_VERSION: &str = "2.1.340";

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
enum Family {
    Opus,
    Sonnet,
    Haiku,
    Fable,
    Mythos,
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
