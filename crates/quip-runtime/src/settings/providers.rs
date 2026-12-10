//! `[providers]`: the external providers whose models Quip lists (EP §6.7).
//!
//! An absent table means the defaults, and defaults are never written, so a
//! settings file without the table stays readable by older binaries. One
//! that sets a key is refused by them as an unknown table, as every new
//! settings table is.

use super::{SettingsError, SettingsResult};
use quip_agent::compaction::MINIMUM_CONTEXT_CEILING;
use quip_external_config::claude::windows::AUTOCOMPACT_BUFFER;
use serde::{Deserialize, Serialize};

/// The smallest Claude context ceiling: Claude Code compacts 33,000 tokens
/// below the window, and this leaves Quip's smallest ceiling below that.
/// A smaller `default_context`, `CLAUDE_CODE_AUTO_COMPACT_WINDOW` or
/// `autoCompactWindow` is raised to it.
pub const MINIMUM_CLAUDE_CONTEXT: u64 = MINIMUM_CONTEXT_CEILING + AUTOCOMPACT_BUFFER;

/// `[providers]`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProvidersSettings {
    #[serde(skip_serializing_if = "ClaudeProviderSettings::is_default")]
    pub claude: ClaudeProviderSettings,
}

impl ProvidersSettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub(super) fn validate(&self) -> SettingsResult<()> {
        self.claude.validate()
    }
}

/// Whether a provider's models are listed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderEnabled {
    /// Listed when Claude Code's configuration names a credential or
    /// endpoint Quip can find.
    Auto,
    /// Always considered; an unusable configuration is reported, never
    /// replaced by another model.
    On,
    /// Never listed or routed. The default until the live gate passes.
    #[default]
    Off,
}

/// How much of Claude's thinking a response shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingDisplaySetting {
    #[default]
    Summarized,
    Omitted,
}

/// The prompt cache lifetime Quip asks for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CacheTtlSetting {
    #[default]
    #[serde(rename = "5m")]
    FiveMinutes,
    #[serde(rename = "1h")]
    OneHour,
}

/// The largest `models` list and concurrency a settings file may set.
const MAX_EXTRA_MODELS: usize = 64;
const MAX_CONCURRENT_REQUESTS: u32 = 64;

/// `[providers.claude]`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClaudeProviderSettings {
    #[serde(skip_serializing_if = "is_default")]
    pub enabled: ProviderEnabled,
    /// Honour Claude Code's model knobs (`CLAUDE_CODE_EFFORT_LEVEL`,
    /// `CLAUDE_CODE_MAX_OUTPUT_TOKENS` and the rest, EP §4.2.6).
    #[serde(skip_serializing_if = "is_true")]
    pub honor_claude_code_env: bool,
    #[serde(skip_serializing_if = "is_default")]
    pub thinking_display: ThinkingDisplaySetting,
    /// `CLAUDE_CODE_PROMPT_CACHE_TTL` wins when honoured.
    #[serde(skip_serializing_if = "is_default")]
    pub cache_ttl: CacheTtlSetting,
    /// The default ceiling for a model with a choice of windows. `None` is
    /// Quip's 400K default for 1M models; Claude Code's
    /// `CLAUDE_CODE_AUTO_COMPACT_WINDOW` applies when this is unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_context: Option<u64>,
    /// Extra wire ids to list.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    /// Requests in flight to Claude at once, across chats.
    #[serde(skip_serializing_if = "is_default_concurrency")]
    pub max_concurrent_requests: u32,
}

impl Default for ClaudeProviderSettings {
    fn default() -> Self {
        Self {
            enabled: ProviderEnabled::Off,
            honor_claude_code_env: true,
            thinking_display: ThinkingDisplaySetting::Summarized,
            cache_ttl: CacheTtlSetting::FiveMinutes,
            default_context: None,
            models: Vec::new(),
            max_concurrent_requests: DEFAULT_CONCURRENCY,
        }
    }
}

const DEFAULT_CONCURRENCY: u32 = 4;

impl ClaudeProviderSettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    fn validate(&self) -> SettingsResult<()> {
        if !(1..=MAX_CONCURRENT_REQUESTS).contains(&self.max_concurrent_requests) {
            return Err(SettingsError::Invalid(
                "providers.claude.max_concurrent_requests must be between 1 and 64",
            ));
        }
        if self
            .default_context
            .is_some_and(|tokens| tokens < MINIMUM_CLAUDE_CONTEXT)
        {
            return Err(SettingsError::Invalid(
                "providers.claude.default_context is below the smallest Claude context ceiling, \
                 49384 tokens",
            ));
        }
        if self.models.len() > MAX_EXTRA_MODELS
            || self.models.iter().any(|model| {
                model.trim().is_empty()
                    || model.len() > 256
                    || model.chars().any(|c| c.is_control() || c.is_whitespace())
            })
        {
            return Err(SettingsError::Invalid(
                "providers.claude.models must be at most 64 bounded model ids",
            ));
        }
        Ok(())
    }
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

fn is_true(value: &bool) -> bool {
    *value
}

fn is_default_concurrency(value: &u32) -> bool {
    *value == DEFAULT_CONCURRENCY
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_never_written_and_keys_parse() {
        let defaults = ProvidersSettings::default();
        assert!(defaults.is_default());
        assert_eq!(toml_edit::ser::to_string(&defaults).unwrap(), "");
        assert_eq!(defaults.claude.enabled, ProviderEnabled::Off);
        let parsed: ProvidersSettings = toml_edit::de::from_str(
            "[claude]\nenabled = \"auto\"\nhonor_claude_code_env = false\n\
             thinking_display = \"omitted\"\ncache_ttl = \"1h\"\ndefault_context = 200000\n\
             models = [\"claude-opus-4-6\"]\nmax_concurrent_requests = 2\n",
        )
        .unwrap();
        assert_eq!(
            parsed.claude,
            ClaudeProviderSettings {
                enabled: ProviderEnabled::Auto,
                honor_claude_code_env: false,
                thinking_display: ThinkingDisplaySetting::Omitted,
                cache_ttl: CacheTtlSetting::OneHour,
                default_context: Some(200_000),
                models: vec!["claude-opus-4-6".into()],
                max_concurrent_requests: 2,
            }
        );
        parsed.validate().unwrap();
        assert!(toml_edit::de::from_str::<ProvidersSettings>("[claude]\nmodel = \"x\"\n").is_err());
        assert!(
            toml_edit::de::from_str::<ProvidersSettings>("[codex]\nenabled = \"on\"\n").is_err()
        );
        for invalid in [
            ClaudeProviderSettings {
                max_concurrent_requests: 0,
                ..ClaudeProviderSettings::default()
            },
            ClaudeProviderSettings {
                default_context: Some(1_000),
                ..ClaudeProviderSettings::default()
            },
            ClaudeProviderSettings {
                default_context: Some(MINIMUM_CLAUDE_CONTEXT - 1),
                ..ClaudeProviderSettings::default()
            },
            ClaudeProviderSettings {
                models: vec!["two words".into()],
                ..ClaudeProviderSettings::default()
            },
        ] {
            assert!(invalid.validate().is_err(), "{invalid:?}");
        }
    }
}
