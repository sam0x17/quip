//! `[providers]`: the external providers whose models Quip lists (EP §6.7).
//!
//! An absent table means the defaults, and defaults are never written, so a
//! settings file without the table stays readable by older binaries. One
//! that sets a key is refused by them as an unknown table, as every new
//! settings table is.

use super::{SettingsError, SettingsResult};
use quip_agent::compaction::MINIMUM_CONTEXT_CEILING;
pub use quip_external_config::claude::transport::{
    SessionEnabled as ClaudeSessionEnabled, SettingSources as ClaudeSettingSources,
    TransportSetting as ClaudeTransportSetting,
};
use quip_external_config::claude::windows::AUTOCOMPACT_BUFFER;
pub use quip_external_config::codex::transport::TransportSetting as CodexTransportSetting;
use serde::{Deserialize, Serialize};
use std::time::Duration;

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
    #[serde(skip_serializing_if = "CodexProviderSettings::is_default")]
    pub codex: CodexProviderSettings,
}

impl ProvidersSettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub(super) fn validate(&self) -> SettingsResult<()> {
        self.claude.validate()?;
        self.codex.validate()
    }
}

/// Whether a provider's models are listed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderEnabled {
    /// The default: listed when the CLI's configuration names a credential,
    /// endpoint or login Quip can find, and otherwise hidden. Detection
    /// never selects one of the provider's models.
    #[default]
    Auto,
    /// Always considered; an unusable configuration is reported, never
    /// replaced by another model.
    On,
    /// Never listed or routed: the kill switch.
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
    /// Direct to the Messages API, through the Claude-session transport, or
    /// chosen per login (CT §3.2).
    #[serde(skip_serializing_if = "is_default")]
    pub transport: ClaudeTransportSetting,
    /// `[providers.claude.session]`.
    #[serde(skip_serializing_if = "ClaudeSessionSettings::is_default")]
    pub session: ClaudeSessionSettings,
}

impl Default for ClaudeProviderSettings {
    fn default() -> Self {
        Self {
            enabled: ProviderEnabled::Auto,
            honor_claude_code_env: true,
            thinking_display: ThinkingDisplaySetting::Summarized,
            cache_ttl: CacheTtlSetting::FiveMinutes,
            default_context: None,
            models: Vec::new(),
            max_concurrent_requests: DEFAULT_CONCURRENCY,
            transport: ClaudeTransportSetting::Auto,
            session: ClaudeSessionSettings::default(),
        }
    }
}

/// How the Claude-session transport checks each step (CT §12.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClaudeSessionAudit {
    /// Claude Code's own request records in the step's session file.
    #[default]
    Records,
    /// `--no-session-persistence` and Claude Code's debug log, which shows
    /// hidden resends but not the content.
    DebugLog,
}

/// `[providers.claude.session]` (CT §3.2), from Quip's user settings only:
/// Quip's settings have no project layer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClaudeSessionSettings {
    /// `auto` serves subscription logins and setup tokens and keeps the
    /// other kinds opt-in; `on` serves every eligible kind; `off` is the
    /// kill switch: no `claude -p` at all.
    #[serde(skip_serializing_if = "is_default")]
    pub enabled: ClaudeSessionEnabled,
    /// `none` runs each step with `--setting-sources ""`; `user` loads the
    /// user's Claude Code settings with hooks and plugins turned off.
    #[serde(skip_serializing_if = "is_default")]
    pub setting_sources: ClaudeSettingSources,
    /// Steps in flight at once, across chats; 0 is 2 for subscription
    /// kinds and 4 otherwise (CT §13).
    #[serde(skip_serializing_if = "is_default")]
    pub max_concurrent: u32,
    #[serde(skip_serializing_if = "is_default")]
    pub audit: ClaudeSessionAudit,
}

impl ClaudeSessionSettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    fn validate(&self) -> SettingsResult<()> {
        if self.max_concurrent > MAX_CONCURRENT_REQUESTS {
            return Err(SettingsError::Invalid(
                "providers.claude.session.max_concurrent must be between 0 and 64",
            ));
        }
        Ok(())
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
        if !bounded_models(&self.models) {
            return Err(SettingsError::Invalid(
                "providers.claude.models must be at most 64 bounded model ids",
            ));
        }
        self.session.validate()
    }
}

/// Whether a `models` list is at most 64 ids of at most 256 bytes, without
/// spaces or control characters.
fn bounded_models(models: &[String]) -> bool {
    models.len() <= MAX_EXTRA_MODELS
        && models.iter().all(|model| {
            !model.trim().is_empty()
                && model.len() <= 256
                && !model.chars().any(|c| c.is_control() || c.is_whitespace())
        })
}

/// The `reasoning.summary` Quip asks Codex models for when Codex's own
/// `model_reasoning_summary` is not set (EP §4.3.3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningSummarySetting {
    #[default]
    Auto,
    Concise,
    Detailed,
    None,
}

impl ReasoningSummarySetting {
    /// The value Codex's catalog and the Responses API use.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Concise => "concise",
            Self::Detailed => "detailed",
            Self::None => "none",
        }
    }
}

/// `[providers.codex]` (EP §6.7).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CodexProviderSettings {
    #[serde(skip_serializing_if = "is_default")]
    pub enabled: ProviderEnabled,
    /// Codex's `--profile <name>`: `$CODEX_HOME/<name>.config.toml` joins
    /// the layers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Codex's `model_reasoning_summary` wins when set.
    #[serde(skip_serializing_if = "is_default")]
    pub reasoning_summary: ReasoningSummarySetting,
    /// List Responses Lite and code-mode-only models, marked untested
    /// (EP §5.3.4).
    #[serde(skip_serializing_if = "is_default")]
    pub untested_models: bool,
    /// Extra model slugs to list.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    /// Requests in flight to Codex providers at once, across chats.
    #[serde(skip_serializing_if = "is_default_concurrency")]
    pub max_concurrent_requests: u32,
    /// The variable whose value is the bearer for a provider that needs the
    /// Codex login, which the direct path can't use. TOML and command line
    /// only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credential_env: Option<String>,
    /// Direct, through the Codex pipe, or chosen per login (CP §3.2).
    #[serde(skip_serializing_if = "is_default")]
    pub transport: CodexTransportSetting,
    /// `[providers.codex.pipe]`.
    #[serde(skip_serializing_if = "CodexPipeSettings::is_default")]
    pub pipe: CodexPipeSettings,
}

impl Default for CodexProviderSettings {
    fn default() -> Self {
        Self {
            enabled: ProviderEnabled::Auto,
            profile: None,
            reasoning_summary: ReasoningSummarySetting::Auto,
            untested_models: false,
            models: Vec::new(),
            max_concurrent_requests: DEFAULT_CONCURRENCY,
            credential_env: None,
            transport: CodexTransportSetting::Auto,
            pipe: CodexPipeSettings::default(),
        }
    }
}

/// The service tier a pipe thread asks for (CP §9.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceTierSetting {
    /// Clears the user's configured tier, as the direct path sends none.
    #[default]
    Default,
    /// The user's configured tier applies.
    Inherit,
    Fast,
    Flex,
}

/// `[providers.codex.pipe]` (CP §3.2), from Quip's user settings only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CodexPipeSettings {
    /// `false` is the kill switch: Quip never attaches to the daemon.
    #[serde(skip_serializing_if = "is_true")]
    pub enabled: bool,
    /// Steps in flight through the pipe at once, across chats; 0 is 2 for a
    /// ChatGPT login and 4 otherwise (CP §13).
    #[serde(skip_serializing_if = "is_default")]
    pub max_concurrent: u32,
    /// Session threads held open in the daemon (CP §5.4).
    #[serde(skip_serializing_if = "is_default_live_threads")]
    pub max_live_threads: u32,
    /// Releases a session thread unused for this long: a whole number of
    /// seconds, minutes or hours, such as `10m`.
    #[serde(skip_serializing_if = "is_default_idle_ttl")]
    pub idle_ttl: String,
    /// `false` runs each step on a fresh thread (CP §5.5).
    #[serde(skip_serializing_if = "is_true")]
    pub session_threads: bool,
    #[serde(skip_serializing_if = "is_default")]
    pub service_tier: ServiceTierSetting,
}

const DEFAULT_LIVE_THREADS: u32 = 4;
const DEFAULT_IDLE_TTL: &str = "10m";
const MIN_IDLE_TTL: Duration = Duration::from_secs(10);
const MAX_IDLE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

impl Default for CodexPipeSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            max_concurrent: 0,
            max_live_threads: DEFAULT_LIVE_THREADS,
            idle_ttl: DEFAULT_IDLE_TTL.into(),
            session_threads: true,
            service_tier: ServiceTierSetting::Default,
        }
    }
}

impl CodexPipeSettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// `idle_ttl` as a duration; the default for a value that doesn't
    /// parse, which validation refuses.
    pub fn idle_ttl(&self) -> Duration {
        parse_duration(&self.idle_ttl).unwrap_or(Duration::from_secs(600))
    }

    fn validate(&self) -> SettingsResult<()> {
        if self.max_concurrent > MAX_CONCURRENT_REQUESTS {
            return Err(SettingsError::Invalid(
                "providers.codex.pipe.max_concurrent must be between 0 and 64",
            ));
        }
        if !(1..=64).contains(&self.max_live_threads) {
            return Err(SettingsError::Invalid(
                "providers.codex.pipe.max_live_threads must be between 1 and 64",
            ));
        }
        if !parse_duration(&self.idle_ttl)
            .is_some_and(|ttl| (MIN_IDLE_TTL..=MAX_IDLE_TTL).contains(&ttl))
        {
            return Err(SettingsError::Invalid(
                "providers.codex.pipe.idle_ttl must be a duration such as \"10m\", between 10s \
                 and 24h",
            ));
        }
        Ok(())
    }
}

/// `90s`, `10m` or `2h`: a whole number and one unit.
fn parse_duration(text: &str) -> Option<Duration> {
    let text = text.trim();
    let unit = text.chars().last()?;
    let seconds = match unit {
        's' => 1,
        'm' => 60,
        'h' => 60 * 60,
        _ => return None,
    };
    let number = &text[..text.len() - 1];
    if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let value: u64 = number.parse().ok()?;
    value.checked_mul(seconds).map(Duration::from_secs)
}

fn is_default_live_threads(value: &u32) -> bool {
    *value == DEFAULT_LIVE_THREADS
}

fn is_default_idle_ttl(value: &String) -> bool {
    value == DEFAULT_IDLE_TTL
}

impl CodexProviderSettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    fn validate(&self) -> SettingsResult<()> {
        if !(1..=MAX_CONCURRENT_REQUESTS).contains(&self.max_concurrent_requests) {
            return Err(SettingsError::Invalid(
                "providers.codex.max_concurrent_requests must be between 1 and 64",
            ));
        }
        if self.profile.as_deref().is_some_and(|name| {
            name.len() > 64 || !quip_external_config::codex::layers::is_profile_name(name)
        }) {
            return Err(SettingsError::Invalid(
                "providers.codex.profile must be a Codex profile name: letters, digits, _ and -",
            ));
        }
        if self.credential_env.as_deref().is_some_and(|name| {
            name.is_empty()
                || name.len() > 128
                || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        }) {
            return Err(SettingsError::Invalid(
                "providers.codex.credential_env must be an environment variable name",
            ));
        }
        if !bounded_models(&self.models) {
            return Err(SettingsError::Invalid(
                "providers.codex.models must be at most 64 bounded model ids",
            ));
        }
        self.pipe.validate()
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
        assert_eq!(defaults.claude.enabled, ProviderEnabled::Auto);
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
                ..ClaudeProviderSettings::default()
            }
        );
        parsed.validate().unwrap();
        assert!(toml_edit::de::from_str::<ProvidersSettings>("[claude]\nmodel = \"x\"\n").is_err());
        assert!(toml_edit::de::from_str::<ProvidersSettings>("[codex]\nmodel = \"x\"\n").is_err());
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

    #[test]
    fn codex_keys_parse_and_ship_auto() {
        let defaults = CodexProviderSettings::default();
        assert_eq!(defaults.enabled, ProviderEnabled::Auto);
        assert_eq!(defaults.reasoning_summary.as_str(), "auto");
        let parsed: ProvidersSettings = toml_edit::de::from_str(
            "[codex]\nenabled = \"on\"\nprofile = \"work\"\nreasoning_summary = \"none\"\n\
             untested_models = true\nmodels = [\"gpt-oss:20b\"]\nmax_concurrent_requests = 2\n\
             credential_env = \"MY_GATEWAY_KEY\"\n",
        )
        .unwrap();
        assert_eq!(
            parsed.codex,
            CodexProviderSettings {
                enabled: ProviderEnabled::On,
                profile: Some("work".into()),
                reasoning_summary: ReasoningSummarySetting::None,
                untested_models: true,
                models: vec!["gpt-oss:20b".into()],
                max_concurrent_requests: 2,
                credential_env: Some("MY_GATEWAY_KEY".into()),
                ..CodexProviderSettings::default()
            }
        );
        parsed.validate().unwrap();
        // Only what differs from the defaults is written.
        assert_eq!(
            toml_edit::ser::to_string(&ProvidersSettings {
                codex: CodexProviderSettings {
                    enabled: ProviderEnabled::Off,
                    ..CodexProviderSettings::default()
                },
                ..ProvidersSettings::default()
            })
            .unwrap(),
            "codex = { enabled = \"off\" }\n"
        );
        // The kill switch is written and read back; `auto` is the default.
        let off: ProvidersSettings =
            toml_edit::de::from_str("[claude]\nenabled = \"off\"\n[codex]\nenabled = \"off\"\n")
                .unwrap();
        assert_eq!(off.claude.enabled, ProviderEnabled::Off);
        assert_eq!(off.codex.enabled, ProviderEnabled::Off);
        let auto: ProvidersSettings =
            toml_edit::de::from_str("[claude]\nenabled = \"auto\"\n").unwrap();
        assert!(auto.is_default());
        assert_eq!(
            toml_edit::ser::to_string(&ProvidersSettings::default()).unwrap(),
            ""
        );
        for invalid in [
            CodexProviderSettings {
                profile: Some("../work".into()),
                ..CodexProviderSettings::default()
            },
            CodexProviderSettings {
                profile: Some(String::new()),
                ..CodexProviderSettings::default()
            },
            CodexProviderSettings {
                credential_env: Some("MY-KEY".into()),
                ..CodexProviderSettings::default()
            },
            CodexProviderSettings {
                max_concurrent_requests: 65,
                ..CodexProviderSettings::default()
            },
            CodexProviderSettings {
                models: vec![String::new()],
                ..CodexProviderSettings::default()
            },
        ] {
            assert!(invalid.validate().is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn codex_pipe_keys_parse_ship_on_and_write_only_what_differs() {
        let defaults = CodexProviderSettings::default();
        assert_eq!(defaults.transport, CodexTransportSetting::Auto);
        assert!(defaults.pipe.enabled && defaults.pipe.session_threads);
        assert_eq!(defaults.pipe.max_concurrent, 0);
        assert_eq!(defaults.pipe.max_live_threads, 4);
        assert_eq!(defaults.pipe.idle_ttl(), Duration::from_secs(600));
        assert_eq!(defaults.pipe.service_tier, ServiceTierSetting::Default);
        let parsed: ProvidersSettings = toml_edit::de::from_str(
            "[codex]\ntransport = \"codex-pipe\"\n[codex.pipe]\nenabled = false\n\
             max_concurrent = 3\nmax_live_threads = 2\nidle_ttl = \"90s\"\n\
             session_threads = false\nservice_tier = \"flex\"\n",
        )
        .unwrap();
        assert_eq!(parsed.codex.transport, CodexTransportSetting::CodexPipe);
        assert_eq!(
            parsed.codex.pipe,
            CodexPipeSettings {
                enabled: false,
                max_concurrent: 3,
                max_live_threads: 2,
                idle_ttl: "90s".into(),
                session_threads: false,
                service_tier: ServiceTierSetting::Flex,
            }
        );
        assert_eq!(parsed.codex.pipe.idle_ttl(), Duration::from_secs(90));
        parsed.validate().unwrap();
        for transport in ["auto", "direct"] {
            let parsed: ProvidersSettings =
                toml_edit::de::from_str(&format!("[codex]\ntransport = \"{transport}\"\n"))
                    .unwrap();
            assert_eq!(parsed.codex.transport.as_str(), transport);
        }
        assert!(
            toml_edit::de::from_str::<ProvidersSettings>("[codex]\ntransport = \"pipe\"\n")
                .is_err()
        );
        assert!(toml_edit::de::from_str::<ProvidersSettings>("[codex.pipe]\nlive = 1\n").is_err());
        // The kill switch alone is written alone.
        let off = ProvidersSettings {
            codex: CodexProviderSettings {
                pipe: CodexPipeSettings {
                    enabled: false,
                    ..CodexPipeSettings::default()
                },
                ..CodexProviderSettings::default()
            },
            ..ProvidersSettings::default()
        };
        assert_eq!(
            toml_edit::ser::to_string(&off).unwrap(),
            "codex = { pipe = { enabled = false } }\n"
        );
        for invalid in [
            CodexPipeSettings {
                max_concurrent: 65,
                ..CodexPipeSettings::default()
            },
            CodexPipeSettings {
                max_live_threads: 0,
                ..CodexPipeSettings::default()
            },
            CodexPipeSettings {
                idle_ttl: "5s".into(),
                ..CodexPipeSettings::default()
            },
            CodexPipeSettings {
                idle_ttl: "25h".into(),
                ..CodexPipeSettings::default()
            },
            CodexPipeSettings {
                idle_ttl: "ten minutes".into(),
                ..CodexPipeSettings::default()
            },
            CodexPipeSettings {
                idle_ttl: "-1m".into(),
                ..CodexPipeSettings::default()
            },
        ] {
            assert!(invalid.validate().is_err(), "{invalid:?}");
        }
        assert_eq!(parse_duration("2h"), Some(Duration::from_secs(7200)));
        assert_eq!(parse_duration("m"), None);
        assert_eq!(parse_duration("99999999999999999999h"), None);
    }
    #[test]
    fn claude_session_keys_parse_default_on_for_subscriptions_and_the_kill_switch_is_written_alone()
    {
        let defaults = ClaudeProviderSettings::default();
        assert_eq!(defaults.transport, ClaudeTransportSetting::Auto);
        assert_eq!(defaults.session.enabled, ClaudeSessionEnabled::Auto);
        assert_eq!(defaults.session.setting_sources, ClaudeSettingSources::None);
        assert_eq!(defaults.session.max_concurrent, 0);
        assert_eq!(defaults.session.audit, ClaudeSessionAudit::Records);
        let parsed: ProvidersSettings = toml_edit::de::from_str(
            "[claude]\ntransport = \"claude-session\"\n\
             [claude.session]\nenabled = \"on\"\nsetting_sources = \"user\"\n\
             max_concurrent = 3\naudit = \"debug-log\"\n",
        )
        .unwrap();
        assert_eq!(
            parsed.claude.transport,
            ClaudeTransportSetting::ClaudeSession
        );
        assert_eq!(
            parsed.claude.session,
            ClaudeSessionSettings {
                enabled: ClaudeSessionEnabled::On,
                setting_sources: ClaudeSettingSources::User,
                max_concurrent: 3,
                audit: ClaudeSessionAudit::DebugLog,
            }
        );
        parsed.validate().unwrap();
        for transport in ["auto", "direct", "claude-session"] {
            toml_edit::de::from_str::<ProvidersSettings>(&format!(
                "[claude]\ntransport = \"{transport}\"\n"
            ))
            .unwrap();
        }
        for enabled in ["auto", "on", "off"] {
            toml_edit::de::from_str::<ProvidersSettings>(&format!(
                "[claude.session]\nenabled = \"{enabled}\"\n"
            ))
            .unwrap();
        }
        // Unknown values and keys are refused, as an older binary refuses
        // the whole table.
        for invalid in [
            "[claude]\ntransport = \"session\"\n",
            "[claude.session]\nenabled = true\n",
            "[claude.session]\nsetting_sources = \"project\"\n",
            "[claude.session]\naudit = \"none\"\n",
            "[claude.session]\nprofile = \"isolated\"\n",
        ] {
            assert!(
                toml_edit::de::from_str::<ProvidersSettings>(invalid).is_err(),
                "{invalid}"
            );
        }
        // Defaults are never written; the kill switch alone is written alone.
        let off = ProvidersSettings {
            claude: ClaudeProviderSettings {
                session: ClaudeSessionSettings {
                    enabled: ClaudeSessionEnabled::Off,
                    ..ClaudeSessionSettings::default()
                },
                ..ClaudeProviderSettings::default()
            },
            ..ProvidersSettings::default()
        };
        assert_eq!(
            toml_edit::ser::to_string(&off).unwrap(),
            "claude = { session = { enabled = \"off\" } }\n"
        );
        let invalid = ClaudeProviderSettings {
            session: ClaudeSessionSettings {
                max_concurrent: 65,
                ..ClaudeSessionSettings::default()
            },
            ..ClaudeProviderSettings::default()
        };
        assert!(invalid.validate().is_err());
    }
}
