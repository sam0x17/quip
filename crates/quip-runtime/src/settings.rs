//! Persisted execution configuration. Changing this file
//! changes desired configuration; activation is recorded separately at startup.

pub mod apply;
mod extensions;
pub(crate) mod filesystem;
mod live;
mod mcp;
mod providers;
mod store;
mod tables;
pub mod update_notes;
pub use apply::{AppliedState, ApplyClass, SettingsChange, applied_state};
pub use extensions::{ExtensionSettings, ExtensionsSettings};
pub use live::{HotSettings, LiveSettings, SettingsBaseline};
pub use mcp::{McpConnectionScope, McpServerSettings, McpSettings};
pub use providers::{
    CacheTtlSetting, ClaudeProviderSettings, ClaudeSessionAudit, ClaudeSessionEnabled,
    ClaudeSessionSettings, ClaudeSettingSources, ClaudeTransportSetting, CodexPipeSettings,
    CodexProviderSettings, CodexTransportSetting, MINIMUM_CLAUDE_CONTEXT, ProviderEnabled,
    ProvidersSettings, ReasoningSummarySetting, ServiceTierSetting, ThinkingDisplaySetting,
};
pub use quip_types::Appearance;
pub use store::SettingsStore;
pub(crate) use store::{SettingsActivation, SetupSettings};
pub use tables::{AgentPermissionsError, AgentPermissionsWrite, AgentTables, AgentsRead};

use crate::{AgentSettings, ExecutionConfig, execution::BackendModels};
use quip_models::{EndpointConfig, catalog::catalog_entry};
pub use quip_types::{
    ContextPreferences, GoalPreferences, ImagePreferences, MAX_SYSTEM_PROMPT_BYTES, PromptTooLarge,
    QueueMode, QueueModes, ReasoningSettings, SecurityPreferences, ThinkingPreferences,
    ToolSettings, UiPreferences, UntrustedContent,
};
use quip_types::{DaemonIdentity, DefaultProjectTrust, TimestampMs};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fmt,
    num::{NonZeroU16, NonZeroU32},
    path::{Component, Path, PathBuf},
};

/// New tables are added to schema 1. A build refuses a document with a table
/// or key it does not know, without changing the file, so an older build fails
/// clearly on settings from a newer one.
pub const SETTINGS_SCHEMA_VERSION: u32 = 1;
/// The format of `applied-settings.json`, independent of the settings schema.
pub const APPLIED_RECORD_VERSION: u32 = 1;
/// The earlier install's configuration limit: eight times its 1 MiB prompt limit, which
/// leaves room for TOML escaping of a long prompt.
pub const MAX_SETTINGS_BYTES: usize = 8 * 1024 * 1024;
const DEFAULT_LIGHTPANDA_IDLE_SECONDS: u64 = 60;

pub type SettingsResult<T> = Result<T, SettingsError>;

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("settings file is absent; initialize settings explicitly")]
    Missing,
    #[error("settings already exist")]
    AlreadyExists,
    #[error("settings changed since they were read; reload before updating")]
    Conflict,
    #[error(
        "Quip saved no changes. Finish the approved offline service update before editing settings."
    )]
    OfflineUpdate,
    #[error("settings schema {0} is unsupported")]
    UnsupportedVersion(u32),
    #[error("invalid settings: {0}")]
    Invalid(&'static str),
    /// A key name, never a value. A newer build may have written it.
    #[error(
        "invalid settings: `{0}` is not a setting this build knows; remove it or use the Quip build that added it"
    )]
    UnknownSetting(String),
    /// A required key's name, such as an MCP stdio server's `cwd`.
    #[error("invalid settings: `{0}` is required but missing")]
    MissingSetting(String),
    /// A custom prompt over [`MAX_SYSTEM_PROMPT_BYTES`], named by its size.
    #[error(transparent)]
    PromptTooLarge(#[from] PromptTooLarge),
    #[error("model credential: {0}")]
    Credential(&'static str),
    #[error("managed llama.cpp: {0}")]
    ManagedLlama(String),
    #[error(transparent)]
    ManagedOmlx(#[from] crate::engine::omlx::OmlxError),
    #[error("settings filesystem operation failed: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub schema_version: u32,
    pub revision: u64,
    /// Check for Quip updates in the background while a terminal chat is open.
    #[serde(default = "enabled_by_default", skip_serializing_if = "is_enabled")]
    pub auto_update: bool,
    pub execution: ExecutionSettings,
    #[serde(default)]
    pub system_prompt: String,
    /// Additional Markdown prompt files or directories, relative to the session cwd.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prompt_paths: Vec<PathBuf>,
    /// Additional theme files or directories for the terminal. Relative
    /// entries start at the config directory, and a leading `~` names the
    /// home directory. Globs filter configured paths. The terminal also
    /// applies exclusions and exact overrides to automatic discovery.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub theme_paths: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_editor: Option<String>,
    #[serde(default, skip_serializing_if = "appearance_is_default")]
    pub appearance: Appearance,
    #[serde(default)]
    pub skills: SkillPreferences,
    #[serde(default, skip_serializing_if = "AgentSettings::is_default")]
    pub agents: AgentSettings,
    #[serde(default, skip_serializing_if = "ModelStorage::is_default")]
    pub model_storage: ModelStorage,
    #[serde(default, skip_serializing_if = "McpSettings::is_empty")]
    pub mcp: McpSettings,
    #[serde(default, skip_serializing_if = "ExtensionsSettings::is_empty")]
    pub extensions: ExtensionsSettings,
    /// The tools every chat starts from and those no chat may use, read at
    /// each tool check.
    #[serde(default, skip_serializing_if = "ToolSettings::is_default")]
    pub tools: ToolSettings,
    #[serde(default, skip_serializing_if = "ContextPreferences::is_default")]
    pub context: ContextPreferences,
    #[serde(default, skip_serializing_if = "ThinkingPreferences::is_default")]
    pub thinking: ThinkingPreferences,
    #[serde(default, skip_serializing_if = "ReasoningSettings::is_default")]
    pub reasoning: ReasoningSettings,
    #[serde(default, skip_serializing_if = "GoalPreferences::is_default")]
    pub goals: GoalPreferences,
    #[serde(default, skip_serializing_if = "UiPreferences::is_default")]
    pub ui: UiPreferences,
    #[serde(default, skip_serializing_if = "ImagePreferences::is_default")]
    pub images: ImagePreferences,
    /// `[retry]`: the automatic retry of a model request that failed
    /// transiently. A run reads it again at each failed request.
    #[serde(default, skip_serializing_if = "RetrySettings::is_default")]
    pub retry: RetrySettings,
    /// Deliver pending steering together at the next safe boundary by
    /// default. Explicit one-at-a-time delivery remains available.
    #[serde(default, skip_serializing_if = "QueueMode::is_default")]
    pub steering_mode: QueueMode,
    /// Deliver pending follow-ups together when the turn would end by default.
    #[serde(default, skip_serializing_if = "QueueMode::is_default")]
    pub follow_up_mode: QueueMode,
    /// `[providers]`: external providers whose models chats can use.
    #[serde(default, skip_serializing_if = "ProvidersSettings::is_default")]
    pub providers: ProvidersSettings,
    /// Prompt-injection defenses; written only when not the default.
    #[serde(default, skip_serializing_if = "SecurityPreferences::is_default")]
    pub security: SecurityPreferences,
    #[serde(default = "enabled_by_default", skip_serializing_if = "is_enabled")]
    pub lightpanda: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lightpanda_executable: Option<PathBuf>,
    #[serde(
        default = "lightpanda_idle_seconds",
        skip_serializing_if = "lightpanda_default_timeout"
    )]
    pub lightpanda_idle_timeout_seconds: u64,
    /// Whether a project folder's MCP servers and extensions start when
    /// neither the chat's grant nor a saved decision decides the folder. `ask` (the default, which the file omits) starts
    /// none until the user decides; `always` starts new and changed ones
    /// without saving anything, unless the folder is decided untrusted;
    /// `never` starts none and never asks.
    #[serde(default, skip_serializing_if = "DefaultProjectTrust::is_ask")]
    pub default_project_trust: DefaultProjectTrust,
    /// Continue a model download from the Pirate Face BitTorrent swarm when
    /// Hugging Face is unreachable or refuses it. Each model download reads
    /// it when it starts.
    #[serde(default = "enabled_by_default", skip_serializing_if = "is_enabled")]
    pub pirate_face_fallback: bool,
    #[serde(default, skip_serializing_if = "CapacitySettings::is_default")]
    pub capacity: CapacitySettings,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            schema_version: SETTINGS_SCHEMA_VERSION,
            revision: 0,
            auto_update: enabled_by_default(),
            execution: ExecutionSettings::JournalOnly,
            system_prompt: String::new(),
            prompt_paths: Vec::new(),
            theme_paths: Vec::new(),
            external_editor: None,
            appearance: Appearance::default(),
            skills: SkillPreferences::default(),
            agents: AgentSettings::default(),
            model_storage: ModelStorage::default(),
            mcp: McpSettings::default(),
            extensions: ExtensionsSettings::default(),
            tools: ToolSettings::default(),
            context: ContextPreferences::default(),
            thinking: ThinkingPreferences::default(),
            reasoning: ReasoningSettings::default(),
            goals: GoalPreferences::default(),
            ui: UiPreferences::default(),
            images: ImagePreferences::default(),
            retry: RetrySettings::default(),
            steering_mode: QueueMode::default(),
            follow_up_mode: QueueMode::default(),
            providers: ProvidersSettings::default(),
            security: SecurityPreferences::default(),
            lightpanda: enabled_by_default(),
            lightpanda_executable: None,
            lightpanda_idle_timeout_seconds: lightpanda_idle_seconds(),
            default_project_trust: DefaultProjectTrust::Ask,
            pirate_face_fallback: enabled_by_default(),
            capacity: CapacitySettings::default(),
        }
    }
}

/// How the daemon keeps the engine's capacity measured (design sections
/// 5.5a, 6.5 and 6.6) and which GPUs managed llama.cpp uses. The table is
/// written only when a value differs from its default. Builds before it
/// refuse a file that has it, so remove the `[capacity]` table before
/// rolling back to one; builds before `gpus` refuse that key, so remove it,
/// or set it to `all`, before rolling back to one of those.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct CapacitySettings {
    /// What happens when the receipt is stale or missing: `prompt` says so,
    /// `idle` also probes once the daemon is idle, `off` says so only in
    /// doctor.
    #[serde(skip_serializing_if = "probe_off")]
    pub auto_probe: quip_types::AutoProbe,
    /// Keep a llama.cpp load that put part of the model on the CPU, with a
    /// persistent notice, instead of unloading it and waiting for GPU
    /// memory. Production then lets llama.cpp fit the model to the free GPU
    /// memory, and a context pin may exceed the full-offload measurement.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub allow_partial_offload: bool,
    /// The GPUs managed llama.cpp may use: every eligible one (`all`, the
    /// default, which the file leaves out), or those with the listed UUIDs.
    /// Each engine launch reads it.
    #[serde(skip_serializing_if = "crate::capacity::host::GpuChoice::is_all")]
    pub gpus: crate::capacity::host::GpuChoice,
    /// Explicit Mac rows. Remove the table before rolling back to a
    /// binary that predates it. Older readers reject unknown keys.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<crate::capacity::elastic::CapacityPlanSettings>,
}

// An omitted setting is opt-in only. An omitted field on the daemon
// protocol still means Prompt for compatibility with older peers.
impl Default for CapacitySettings {
    fn default() -> Self {
        Self {
            auto_probe: quip_types::AutoProbe::Off,
            allow_partial_offload: false,
            gpus: Default::default(),
            plan: None,
        }
    }
}

fn probe_off(mode: &quip_types::AutoProbe) -> bool {
    *mode == quip_types::AutoProbe::Off
}

impl CapacitySettings {
    // Keep a hand-edited file readable. The running engine must see a
    // tighter cap immediately, even when the requested mode conflicts.
    pub(crate) fn validate_gpu_edit(&self) -> SettingsResult<()> {
        if self.allow_partial_offload && self.gpus.has_limits() {
            return Err(SettingsError::Invalid(
                "partial offload requires an unrestricted GPU budget. Turn off capacity.allow_partial_offload or remove the GPU limits",
            ));
        }
        Ok(())
    }

    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    fn validate(&self) -> SettingsResult<()> {
        if self.auto_probe == quip_types::AutoProbe::Unknown {
            return Err(SettingsError::Invalid(
                "capacity.auto_probe must be prompt, idle or off",
            ));
        }
        self.gpus.validate().map_err(SettingsError::Invalid)?;
        Ok(())
    }
}

/// `[retry]`: whether and how a run retries a model request that failed
/// transiently, such as a dropped connection or a 503 while the engine
/// reloads. Each failed request may be retried `max_retries` times, after
/// `base_delay_ms`, then twice as long each time up to `max_delay_ms`. A
/// server's `Retry-After` raises a delay up to that cap, and one above the
/// cap ends the retries. The defaults, which are never written, are two
/// retries after 2 and 4 seconds. A run reads the table again at each
/// failure, so a save applies at the next failure without a restart.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct RetrySettings {
    #[serde(skip_serializing_if = "RetrySettings::is_default_enabled")]
    pub enabled: bool,
    /// Retries per failed request, at most [`quip_types::MAX_MODEL_RETRIES`].
    #[serde(skip_serializing_if = "RetrySettings::is_default_max_retries")]
    pub max_retries: u32,
    /// The first backoff, from 100 ms to one minute.
    #[serde(skip_serializing_if = "RetrySettings::is_default_base_delay")]
    pub base_delay_ms: u64,
    /// The longest backoff, from `base_delay_ms` to ten minutes.
    #[serde(skip_serializing_if = "RetrySettings::is_default_max_delay")]
    pub max_delay_ms: u64,
}

impl Default for RetrySettings {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl RetrySettings {
    const DEFAULT: Self = Self {
        enabled: quip_agent::executor::RetryPolicy::BASELINE.enabled,
        max_retries: quip_agent::executor::RetryPolicy::BASELINE.max_retries,
        base_delay_ms: quip_agent::executor::RetryPolicy::BASELINE.base_delay_ms,
        max_delay_ms: quip_agent::executor::RetryPolicy::BASELINE.max_delay_ms,
    };
    /// The shortest first backoff the table accepts.
    pub const MIN_BASE_DELAY_MS: u64 = 100;
    /// The longest first backoff the table accepts.
    pub const MAX_BASE_DELAY_MS: u64 = 60_000;

    pub fn is_default(&self) -> bool {
        *self == Self::DEFAULT
    }

    fn is_default_enabled(value: &bool) -> bool {
        *value == Self::DEFAULT.enabled
    }

    fn is_default_max_retries(value: &u32) -> bool {
        *value == Self::DEFAULT.max_retries
    }

    fn is_default_base_delay(value: &u64) -> bool {
        *value == Self::DEFAULT.base_delay_ms
    }

    fn is_default_max_delay(value: &u64) -> bool {
        *value == Self::DEFAULT.max_delay_ms
    }

    /// The policy a run applies at its next failure.
    pub fn policy(&self) -> quip_agent::executor::RetryPolicy {
        quip_agent::executor::RetryPolicy {
            enabled: self.enabled,
            max_retries: self.max_retries,
            base_delay_ms: self.base_delay_ms,
            max_delay_ms: self.max_delay_ms,
        }
    }

    /// The messages name keys and bounds, never the saved value.
    pub(crate) fn validate(&self) -> SettingsResult<()> {
        const _: () = assert!(
            quip_types::MAX_MODEL_RETRIES == 10 && quip_types::MAX_RETRY_DELAY_MS == 600_000,
            "the retry messages below state these bounds"
        );
        if self.max_retries > quip_types::MAX_MODEL_RETRIES {
            return Err(SettingsError::Invalid(
                "retry.max_retries must be at most 10",
            ));
        }
        if !(Self::MIN_BASE_DELAY_MS..=Self::MAX_BASE_DELAY_MS).contains(&self.base_delay_ms) {
            return Err(SettingsError::Invalid(
                "retry.base_delay_ms must be between 100 and 60000",
            ));
        }
        if !(self.base_delay_ms..=quip_types::MAX_RETRY_DELAY_MS).contains(&self.max_delay_ms) {
            return Err(SettingsError::Invalid(
                "retry.max_delay_ms must be at least retry.base_delay_ms and at most 600000",
            ));
        }
        Ok(())
    }
}

fn appearance_is_default(appearance: &Appearance) -> bool {
    *appearance == Appearance::default()
}

/// The key named by a deserializer's unknown-field message. Other messages can
/// quote values, which may be secrets, so only a plain key name is returned.
fn unknown_setting(message: &str) -> Option<String> {
    named_field(message, "unknown field `")
}

/// The key a deserializer error says is missing: a name, never a value.
fn missing_setting(message: &str) -> Option<String> {
    named_field(message, "missing field `")
}

fn named_field(message: &str, prefix: &str) -> Option<String> {
    let name = message.strip_prefix(prefix)?.split('`').next()?;
    (!name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')))
    .then(|| name.to_owned())
}

/// The error for a document the deserializer refused: the unknown or
/// missing key it names, or else a general one.
fn decode_error(message: &str) -> SettingsError {
    if let Some(name) = unknown_setting(message) {
        return SettingsError::UnknownSetting(name);
    }
    if let Some(name) = missing_setting(message) {
        return SettingsError::MissingSetting(name);
    }
    if let Some(refusal) = crate::capacity::host::choice::refusal(message) {
        return SettingsError::Invalid(refusal);
    }
    SettingsError::Invalid("unknown fields or invalid field types")
}

fn enabled_by_default() -> bool {
    true
}

fn lightpanda_idle_seconds() -> u64 {
    DEFAULT_LIGHTPANDA_IDLE_SECONDS
}

fn is_enabled(enabled: &bool) -> bool {
    *enabled
}

fn lightpanda_default_timeout(seconds: &u64) -> bool {
    *seconds == lightpanda_idle_seconds()
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExecutionSettings {
    JournalOnly,
    ExternalQwen(ExternalQwenSettings),
    ManagedOmlx(ManagedOmlxSettings),
    ManagedLlamaCpp(ManagedLlamaSettings),
}

/// Managed Linux CUDA settings. On supported GPUs, multiple chats can
/// share one model while each reserves its own context window. A matching
/// capacity receipt sets the automatic ceiling. Otherwise Quip estimates
/// it from GPU memory and falls back to 32,768 tokens without GPU facts.
/// Reasoning tokens count against the output limit.
///
/// `context_tokens` and `output_tokens` are pins. Saved settings omit a
/// capacity the user did not choose, and a missing value follows the shipped
/// default, including later measured changes. An explicit value stays in the
/// file and is a pin, even when it equals the default. Builds from before
/// pins read both keys the same way, so a binary rollback needs no edit.
///
/// `allow_unqualified_gpu`, which `quip setup --allow-unqualified-gpu`
/// saves, is written only when set. Builds before it refuse a file that sets
/// it, so remove the line before rolling back to one.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ManagedLlamaSettings {
    pub model: String,
    /// Percentage of each selected GPU’s VRAM kept for the OS and other apps.
    #[serde(skip_serializing_if = "ManagedLlamaSettings::is_default_os_reserve")]
    pub os_reserve_percent: u8,
    pub idle_timeout_seconds: u32,
    /// Context pin in tokens. `None` is automatic: a matching capacity
    /// receipt sets the ceiling. Otherwise Quip estimates it from GPU
    /// memory or uses [`Self::DEFAULT_CONTEXT_TOKENS`] without GPU facts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u32>,
    /// Output pin in tokens. `None` derives the limit from the launched
    /// context; see [`Self::output_tokens_for`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u32>,
    pub max_active_runs: usize,
    pub replay_thinking: bool,
    /// Run on an NVIDIA GPU that meets every requirement but is not a
    /// qualified model. Setup, the engine and the probe then select the GPU
    /// the same way, and a measurement on it says it is unqualified.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub allow_unqualified_gpu: bool,
}

impl Default for ManagedLlamaSettings {
    fn default() -> Self {
        Self {
            model: default_managed_model(),
            os_reserve_percent: Self::DEFAULT_OS_RESERVE_PERCENT,
            idle_timeout_seconds: default_idle_timeout(),
            context_tokens: None,
            output_tokens: None,
            max_active_runs: default_active_runs(),
            replay_thinking: true,
            allow_unqualified_gpu: false,
        }
    }
}

impl ManagedLlamaSettings {
    pub const DEFAULT_OS_RESERVE_PERCENT: u8 = 0;

    fn is_default_os_reserve(percent: &u8) -> bool {
        *percent == Self::DEFAULT_OS_RESERVE_PERCENT
    }

    pub const DEFAULT_CONTEXT_TOKENS: u32 = 32_768;
    /// The largest output limit derived from a context ceiling, the most
    /// output a request reserves.
    pub const MAX_DERIVED_OUTPUT_TOKENS: u32 = 32_768;
    /// Earlier setup releases saved this default explicitly. A saved value
    /// cannot show whether the user chose it, so setup keeps it and explains
    /// how to adopt the current default.
    pub const PREVIOUS_DEFAULT_CONTEXT_TOKENS: u32 = 8_192;
    /// The output limit earlier releases used. Setup releases before the
    /// 32,768-token default saved it explicitly beside the context, and it
    /// is kept and explained the same way.
    pub const PREVIOUS_DEFAULT_OUTPUT_TOKENS: u32 = 1_024;

    /// How setup, the engine and the probe choose this profile's GPU.
    pub fn gpu_options(&self) -> crate::capacity::host::EligibilityOptions {
        crate::capacity::host::EligibilityOptions {
            allow_unqualified_gpu: self.allow_unqualified_gpu,
        }
    }

    /// The context pin, or the minimum default used for validation
    /// before the available hardware is known.
    pub fn configured_context_tokens(&self) -> u32 {
        self.context_tokens.unwrap_or(Self::DEFAULT_CONTEXT_TOKENS)
    }

    /// The `predict` limit of an engine launched with this context: the
    /// pin, or an eighth of the context up to 32,768 tokens, which is what
    /// a request at that ceiling reserves for output. A pin at or above the
    /// context, which a smaller measured ceiling can leave, gives way to the
    /// derived value so the engine can still start.
    pub fn output_tokens_for(&self, context_tokens: u32) -> u32 {
        match self.output_tokens {
            Some(pin) if pin < context_tokens => pin,
            _ => (context_tokens / 8).clamp(1, Self::MAX_DERIVED_OUTPUT_TOKENS),
        }
    }

    /// Explain how to adopt the current defaults when the saved context or
    /// output is an earlier release's default, which setup saved explicitly.
    /// The earlier context is too small for Quip's prompt and tools, and the
    /// earlier output pin caps every reply at 1,024 tokens however large a
    /// measured context is.
    pub fn previous_defaults_notice(&self) -> Option<String> {
        let mut found = Vec::new();
        let mut lines = Vec::new();
        if self.context_tokens == Some(Self::PREVIOUS_DEFAULT_CONTEXT_TOKENS) {
            found.push(
                "The saved RTX 4090 profile uses 8,192 context tokens, the previous default. \
                 Quip's system prompt and tools need about 7,300 tokens with the browser tools, \
                 so agent turns cannot fit; without the pin the context is 32,768 tokens or a \
                 capacity measurement.",
            );
            lines.push(format!(
                "`context_tokens = {}`",
                Self::PREVIOUS_DEFAULT_CONTEXT_TOKENS
            ));
        }
        if self.output_tokens == Some(Self::PREVIOUS_DEFAULT_OUTPUT_TOKENS) {
            found.push(if found.is_empty() {
                "The saved RTX 4090 profile pins output at 1,024 tokens, the previous default. \
                 Every reply, reasoning included, stops there; without the pin a request can \
                 use an eighth of the chat's context ceiling, up to 32,768 tokens."
            } else {
                "It also pins output at 1,024 tokens, the previous default. Every reply, \
                 reasoning included, stops there; without the pin a request can use an eighth \
                 of the chat's context ceiling, up to 32,768 tokens."
            });
            lines.push(format!(
                "`output_tokens = {}`",
                Self::PREVIOUS_DEFAULT_OUTPUT_TOKENS
            ));
        }
        let (chosen, defaults, line) = match lines.len() {
            0 => return None,
            1 => ("this one", "default", "line"),
            _ => ("them", "defaults", "lines"),
        };
        Some(format!(
            "{} Setup keeps saved values because it cannot tell whether you chose {chosen}. To \
             use the current {defaults}, run `quip settings edit`, delete the {} {line} under \
             [execution], and run `quip setup --linux-candidate` again.",
            found.join(" "),
            lines.join(" and "),
        ))
    }

    fn validate(&self) -> SettingsResult<()> {
        if quip_models::catalog::catalog_entry(&self.model).is_none() {
            return Err(SettingsError::Invalid("unknown managed Linux model"));
        }
        if !(1..=64).contains(&self.max_active_runs) {
            return Err(SettingsError::Invalid(
                "active-run limit must be between 1 and 64",
            ));
        }
        validate_os_reserve(self.os_reserve_percent)?;
        let context = self.configured_context_tokens();
        if !(2..=1_048_576).contains(&context)
            || self
                .output_tokens
                .is_some_and(|output| output == 0 || output >= context)
        {
            return Err(SettingsError::Invalid(
                "invalid context or output capacity for the CUDA profile",
            ));
        }
        if self.idle_timeout_seconds > i32::MAX as u32 {
            return Err(SettingsError::Invalid(
                "the CUDA idle timeout must fit a nonnegative 32-bit integer",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ManagedOmlxSettings {
    /// Path to the provisioned virtual environment's Python entry point.
    pub python: PathBuf,
    #[serde(default = "default_managed_model")]
    pub model: String,
    /// Instance pin. `None` uses the measured count, or as many lazy
    /// copies as fit before a measurement. Earlier releases always saved this
    /// key, so an existing file keeps its count as a pin, and a new file
    /// omits it. A build from before automatic counts reads a missing key
    /// as one instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instances: Option<NonZeroU32>,
    /// Percentage of unified memory kept for macOS and other apps.
    #[serde(
        default = "ManagedOmlxSettings::default_os_reserve",
        skip_serializing_if = "ManagedOmlxSettings::is_default_os_reserve"
    )]
    pub os_reserve_percent: u8,
    /// Context pin in tokens, from 16,384 to the model's limit. With
    /// `None`, a matching capacity measurement sets the automatic size.
    /// Builds from before this key refuse a file that sets it, so remove the
    /// line before rolling back to one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u32>,
    #[serde(default = "default_idle_timeout")]
    pub idle_timeout_seconds: u32,
    /// If absent, use an available private loopback port selected at startup.
    pub port: Option<NonZeroU16>,
    #[serde(default = "default_active_runs")]
    pub max_active_runs: usize,
    #[serde(default = "default_replay_thinking")]
    pub replay_thinking: bool,
    /// Read Qwen4's PLE rows from the model files to reduce memory residency.
    #[serde(default, skip_serializing_if = "is_false")]
    pub qwen4_ple_ssd_offload: bool,
    /// Per-target DFlash-2 overrides. Unspecified eligible targets opt in.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub dflash: BTreeMap<String, bool>,
}

impl ManagedOmlxSettings {
    pub const DEFAULT_OS_RESERVE_PERCENT: u8 = 25;

    fn default_os_reserve() -> u8 {
        Self::DEFAULT_OS_RESERVE_PERCENT
    }

    fn is_default_os_reserve(percent: &u8) -> bool {
        *percent == Self::DEFAULT_OS_RESERVE_PERCENT
    }

    pub fn new(python: PathBuf) -> Self {
        Self {
            python,
            model: default_managed_model(),
            instances: None,
            os_reserve_percent: Self::DEFAULT_OS_RESERVE_PERCENT,
            context_tokens: None,
            idle_timeout_seconds: default_idle_timeout(),
            port: None,
            max_active_runs: default_active_runs(),
            replay_thinking: default_replay_thinking(),
            qwen4_ple_ssd_offload: false,
            dflash: BTreeMap::new(),
        }
    }

    /// A preference for one target cannot enable a different checkpoint.
    pub fn dflash_enabled(&self, id: &str) -> bool {
        self.dflash.get(id).copied().unwrap_or(true)
            && quip_models::catalog::catalog_entry(id)
                .and_then(quip_models::catalog::mac_dflash)
                .is_some()
    }

    /// The pinned instance count, or one when the count is automatic.
    pub fn instance_count(&self) -> NonZeroU32 {
        self.instances.unwrap_or(NonZeroU32::MIN)
    }

    pub(crate) fn supports_ple_offload(&self) -> bool {
        quip_models::catalog::catalog_entry(&self.model)
            .is_some_and(|entry| entry.family == quip_models::catalog::QWEN4_FAMILY)
    }

    /// A saved Qwen4 preference can still apply to a peer while the
    /// configured model runs entirely resident.
    pub(crate) fn ple_ssd_offload(&self) -> bool {
        self.qwen4_ple_ssd_offload && self.supports_ple_offload()
    }

    fn validate(&self) -> SettingsResult<()> {
        if self.dflash.keys().any(|id| {
            quip_models::catalog::catalog_entry(id)
                .and_then(quip_models::catalog::mac_dflash)
                .is_none()
        }) {
            return Err(SettingsError::Invalid(
                "execution.dflash requires a supported Muse QAD model ID",
            ));
        }
        if !self.python.is_absolute() || self.python.as_os_str().len() > 4096 {
            return Err(SettingsError::Invalid(
                "managed oMLX requires an absolute Python executable path",
            ));
        }
        let Some(entry) = quip_models::catalog::catalog_entry(&self.model) else {
            return Err(SettingsError::Invalid("unknown model for managed oMLX"));
        };
        if self.context_tokens.is_some_and(|tokens| {
            u64::from(tokens) < quip_agent::compaction::MINIMUM_CONTEXT_CEILING
                || tokens > entry.mac_profile.context_tokens
        }) {
            return Err(SettingsError::Invalid(
                "the oMLX context pin must be between 16,384 tokens and the model's limit",
            ));
        }
        if !(1..=64).contains(&self.max_active_runs) {
            return Err(SettingsError::Invalid(
                "active-run limit must be between 1 and 64",
            ));
        }
        validate_os_reserve(self.os_reserve_percent)?;
        crate::engine::omlx::validate_preferences(
            self.instance_count(),
            self.idle_timeout_seconds,
        )?;
        Ok(())
    }
}

fn validate_os_reserve(percent: u8) -> SettingsResult<()> {
    if percent > 99 {
        return Err(SettingsError::Invalid(
            "execution.os_reserve_percent must be a whole percentage from 0 to 99",
        ));
    }
    Ok(())
}

fn default_managed_model() -> String {
    quip_models::catalog::DEFAULT_MODEL_ID.to_owned()
}

fn default_idle_timeout() -> u32 {
    900
}

fn default_active_runs() -> usize {
    64
}

fn default_replay_thinking() -> bool {
    true
}

fn is_false(value: &bool) -> bool {
    !value
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ExternalQwenSettings {
    pub endpoint: String,
    pub tokenizer_endpoint: Option<String>,
    /// The wire format: `"openai"` (the default) or `"llama_cpp"`, which
    /// sends the managed llama.cpp backend's reasoning fields so an external
    /// llama.cpp server sees the requests Quip ships on Linux.
    #[serde(skip_serializing_if = "ExternalProtocol::is_openai")]
    pub protocol: ExternalProtocol,
    pub model: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub additional_models: Vec<String>,
    pub context_tokens: u64,
    pub output_tokens: u32,
    pub auth: Option<AuthReference>,
    pub inference_slots: usize,
    pub max_active_runs: usize,
    pub replay_thinking: bool,
}

impl Default for ExternalQwenSettings {
    fn default() -> Self {
        Self {
            endpoint: "http://127.0.0.1:8000/v1/chat/completions".into(),
            tokenizer_endpoint: None,
            protocol: ExternalProtocol::OpenAi,
            model: "local-qwen4".into(),
            additional_models: Vec::new(),
            context_tokens: 1_048_576,
            output_tokens: 32_768,
            auth: None,
            inference_slots: 1,
            max_active_runs: 64,
            replay_thinking: true,
        }
    }
}

/// The wire format of an external Qwen endpoint.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum ExternalProtocol {
    #[default]
    #[serde(rename = "openai")]
    OpenAi,
    #[serde(rename = "llama_cpp")]
    LlamaCpp,
}

impl ExternalProtocol {
    fn is_openai(&self) -> bool {
        *self == Self::OpenAi
    }
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ModelStorage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directory: Option<PathBuf>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub locations: BTreeMap<String, PathBuf>,
}

impl ModelStorage {
    fn is_default(&self) -> bool {
        self.directory.is_none() && self.locations.is_empty()
    }

    /// Return the override for a catalog model, or its directory under the shared model root.
    pub fn destination(&self, config: &Path, model: &str) -> SettingsResult<PathBuf> {
        if quip_models::catalog::catalog_entry(model).is_none() {
            return Err(SettingsError::Invalid("unknown model in model storage"));
        }
        if let Some(path) = self.locations.get(model) {
            return model_path(path);
        }
        let root = match &self.directory {
            Some(path) => model_path(path)?,
            None => config.join("models"),
        };
        Ok(root.join(model))
    }

    fn validate(&self) -> SettingsResult<()> {
        if self
            .locations
            .keys()
            .any(|model| quip_models::catalog::catalog_entry(model).is_none())
        {
            return Err(SettingsError::Invalid("unknown model in model storage"));
        }
        for path in self.directory.iter().chain(self.locations.values()) {
            check_model_path(path)?;
        }
        Ok(())
    }
}

fn check_model_path(path: &Path) -> SettingsResult<()> {
    let text = path
        .to_str()
        .ok_or(SettingsError::Invalid("model paths must be UTF-8"))?;
    if text.len() > 4096
        || text.chars().any(char::is_control)
        || !(path.is_absolute() || text.starts_with("~/"))
        || path.components().any(|part| part == Component::ParentDir)
    {
        return Err(SettingsError::Invalid(
            "model directories require an absolute or home-relative path without parent traversal",
        ));
    }
    Ok(())
}

fn model_path(path: &Path) -> SettingsResult<PathBuf> {
    check_model_path(path)?;
    if path.is_absolute() {
        return Ok(path.components().collect());
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or(SettingsError::Invalid(
            "home-relative model path requires HOME",
        ))?;
    Ok(home.join(path.strip_prefix("~").expect("home-relative path")))
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AuthReference {
    Environment { name: String },
    File { path: PathBuf },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialMode {
    Foreground,
    Service,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct SkillPreferences {
    pub enabled: bool,
    pub codex: bool,
    pub claude: bool,
    pub claude_plugins: bool,
    /// The user roots: `~/.quip/skills`, the compatible agent directory's
    /// `skills` and `~/.agents/skills`. Written only when off.
    #[serde(default = "enabled_by_default", skip_serializing_if = "is_enabled")]
    pub user: bool,
    /// The chat's project roots: `.quip/skills`, the legacy project
    /// directory's `skills` and each `.agents/skills` up to the Git root.
    /// Written only when off.
    #[serde(default = "enabled_by_default", skip_serializing_if = "is_enabled")]
    pub project: bool,
    /// The skills shipped with Quip (`conversation-transfer`, `gent` and
    /// `theme-authoring`). Written only when turned off, so older releases
    /// still read the file.
    #[serde(default = "enabled_by_default", skip_serializing_if = "is_enabled")]
    pub builtin: bool,
    pub additional_dirs: Vec<PathBuf>,
    pub disabled_skills: Vec<String>,
}

impl Default for SkillPreferences {
    fn default() -> Self {
        Self {
            enabled: true,
            codex: true,
            claude: true,
            claude_plugins: true,
            user: true,
            project: true,
            builtin: true,
            additional_dirs: Vec::new(),
            disabled_skills: Vec::new(),
        }
    }
}

impl SkillPreferences {
    /// These preferences as skill discovery reads them.
    pub fn skill_settings(&self) -> quip_tools::skills::SkillSettings {
        quip_tools::skills::SkillSettings {
            enabled: self.enabled,
            codex: self.codex,
            claude: self.claude,
            claude_plugins: self.claude_plugins,
            user: self.user,
            project: self.project,
            builtin: self.builtin,
            additional_dirs: self.additional_dirs.clone(),
            disabled_skills: self.disabled_skills.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SettingsStamp {
    pub revision: u64,
    pub digest: String,
}

#[derive(Clone)]
pub struct SettingsSnapshot {
    pub settings: Settings,
    pub stamp: SettingsStamp,
    /// Exact desired document, including comments. Treat as private user data.
    pub toml: String,
    pub(crate) origin: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AppliedSettings {
    pub application: String,
    /// The record format, `APPLIED_RECORD_VERSION`; not the settings schema.
    pub schema_version: u32,
    pub state_dir: PathBuf,
    pub config_dir: PathBuf,
    pub daemon: DaemonIdentity,
    pub captured: Option<SettingsStamp>,
    pub effective_digest: String,
    pub has_overrides: bool,
    pub applied_at_ms: TimestampMs,
}

impl AppliedSettings {
    /// Whether the daemon runs with command-line overrides of the saved
    /// settings. The record of a daemon started without a settings file always
    /// sets `has_overrides`, so without a captured snapshot it counts only
    /// when the daemon's effective settings differ from this build's
    /// defaults.
    pub fn ran_with_overrides(&self) -> bool {
        self.has_overrides
            && (self.captured.is_some()
                || !Settings::default()
                    .to_toml()
                    .is_ok_and(|defaults| digest(defaults.as_bytes()) == self.effective_digest))
    }
}

impl Settings {
    /// `steering_mode` and `follow_up_mode`.
    pub fn queue_modes(&self) -> QueueModes {
        QueueModes {
            steering: self.steering_mode,
            follow_up: self.follow_up_mode,
        }
    }

    pub fn from_toml(document: &str) -> SettingsResult<Self> {
        if document.len() > MAX_SETTINGS_BYTES {
            return Err(SettingsError::Invalid("document exceeds the byte limit"));
        }
        // Look at the version before deserializing the rest. Parser errors can
        // quote secrets from their input, so never expose their Display/Debug.
        let parsed: toml_edit::DocumentMut = document
            .parse()
            .map_err(|_| SettingsError::Invalid("malformed TOML document"))?;
        let version = parsed
            .get("schema_version")
            .and_then(toml_edit::Item::as_integer)
            .and_then(|version| u32::try_from(version).ok())
            .ok_or(SettingsError::Invalid("schema_version is required"))?;
        if version != SETTINGS_SCHEMA_VERSION {
            return Err(SettingsError::UnsupportedVersion(version));
        }
        let settings: Self =
            toml_edit::de::from_str(document).map_err(|error| decode_error(error.message()))?;
        settings.validate()?;
        Ok(settings)
    }

    pub fn to_toml(&self) -> SettingsResult<String> {
        self.validate()?;
        let document = toml_edit::ser::to_string_pretty(self)
            .map_err(|_| SettingsError::Invalid("settings cannot be encoded"))?;
        if document.len() > MAX_SETTINGS_BYTES {
            return Err(SettingsError::Invalid(
                "encoded document exceeds the byte limit",
            ));
        }
        Ok(document)
    }

    /// The Linux launcher, probes and capacity views use the same VRAM ceiling.
    /// The settings editor retains each card's original percentage independently.
    pub fn effective_gpus(&self) -> crate::capacity::host::GpuChoice {
        match &self.execution {
            ExecutionSettings::ManagedLlamaCpp(managed) => {
                self.capacity.gpus.with_reserve(managed.os_reserve_percent)
            }
            _ => self.capacity.gpus.clone(),
        }
    }

    /// Validation does not read credentials, skill bodies, or contact a model.
    pub fn validate(&self) -> SettingsResult<()> {
        if self.schema_version != SETTINGS_SCHEMA_VERSION {
            return Err(SettingsError::UnsupportedVersion(self.schema_version));
        }
        if self.revision > i64::MAX as u64 {
            return Err(SettingsError::Invalid(
                "revision exceeds the supported range",
            ));
        }
        PromptTooLarge::check(&self.system_prompt)?;
        if self.system_prompt.contains('\0') {
            return Err(SettingsError::Invalid("custom prompt contains NUL"));
        }
        if self
            .external_editor
            .as_ref()
            .is_some_and(|editor| editor.len() > 4096 || editor.chars().any(char::is_control))
        {
            return Err(SettingsError::Invalid("invalid external editor command"));
        }
        if self.prompt_paths.len() > 128
            || self.prompt_paths.iter().any(|path| {
                path.to_str()
                    .is_none_or(|p| p.is_empty() || p.len() > 4096 || p.contains('\0'))
            })
        {
            return Err(SettingsError::Invalid(
                "prompt paths must be bounded UTF-8 paths",
            ));
        }
        if self.theme_paths.len() > 128
            || self.theme_paths.iter().any(|path| {
                path.to_str()
                    .is_none_or(|p| p.is_empty() || p.len() > 4096 || p.contains('\0'))
            })
        {
            return Err(SettingsError::Invalid(
                "theme paths must be bounded UTF-8 paths",
            ));
        }
        self.appearance.validate().map_err(SettingsError::Invalid)?;
        self.model_storage.validate()?;
        self.capacity.validate()?;
        if self.capacity.allow_partial_offload
            && matches!(&self.execution, ExecutionSettings::ManagedLlamaCpp(managed) if managed.os_reserve_percent > 0)
        {
            return Err(SettingsError::Invalid(
                "partial offload requires unrestricted VRAM. Turn off capacity.allow_partial_offload or set execution.os_reserve_percent to 0",
            ));
        }
        if let Some(plan) = &self.capacity.plan {
            plan.validate_rows(&self.execution)
                .map_err(SettingsError::Invalid)?;
        }
        self.mcp.validate()?;
        self.extensions.validate()?;
        self.tools.validate().map_err(SettingsError::Invalid)?;
        self.context.validate().map_err(SettingsError::Invalid)?;
        self.thinking.validate().map_err(SettingsError::Invalid)?;
        self.reasoning.validate().map_err(SettingsError::Invalid)?;
        self.ui.validate().map_err(SettingsError::Invalid)?;
        self.retry.validate()?;
        self.providers.validate()?;
        if !self.agents.valid() {
            return Err(SettingsError::Invalid(
                "agent limits or permissions are inconsistent",
            ));
        }
        if let Some(path) = &self.lightpanda_executable
            && (!path.is_absolute()
                || path.as_os_str().len() > 4096
                || path.as_os_str().as_encoded_bytes().contains(&0))
        {
            return Err(SettingsError::Invalid(
                "Lightpanda requires a bounded absolute executable path",
            ));
        }
        if self.lightpanda_idle_timeout_seconds == 0 {
            return Err(SettingsError::Invalid(
                "Lightpanda idle timeout must be positive",
            ));
        }
        if self.skills.additional_dirs.len() > 128
            || self.skills.disabled_skills.len() > quip_types::MAX_DISABLED_SKILLS
        {
            return Err(SettingsError::Invalid(
                "skill preferences exceed their item limit",
            ));
        }
        for path in &self.skills.additional_dirs {
            let text = path
                .to_str()
                .ok_or(SettingsError::Invalid("skill paths must be UTF-8"))?;
            if text.len() > 4096
                || text.contains('\0')
                || !(path.is_absolute() || text.starts_with("~/"))
            {
                return Err(SettingsError::Invalid(
                    "skill directories require absolute or home-relative paths",
                ));
            }
        }
        for name in &self.skills.disabled_skills {
            if name.is_empty()
                || name.len() > quip_types::MAX_DISABLED_SKILL_NAME_BYTES
                || name.chars().any(char::is_control)
            {
                return Err(SettingsError::Invalid(
                    "disabled skill names must be nonempty and bounded",
                ));
            }
        }
        if let ExecutionSettings::ExternalQwen(external) = &self.execution {
            external.endpoint_config()?;
            let mut models = std::collections::HashSet::new();
            if external.additional_models.len() > 63
                || external.models().any(|id| {
                    id.trim() != id
                        || id.is_empty()
                        || id.len() > 1024
                        || id.chars().any(char::is_control)
                        || !models.insert(id)
                })
            {
                return Err(SettingsError::Invalid(
                    "external model IDs must be unique, nonempty and bounded",
                ));
            }
            if !(1..=64).contains(&external.inference_slots)
                || !(1..=64).contains(&external.max_active_runs)
            {
                return Err(SettingsError::Invalid(
                    "inference slots and active-run limits must be between 1 and 64",
                ));
            }
            quip_agent::compaction::CompactionPolicy::for_capacity(
                external.context_tokens,
                u64::from(external.output_tokens),
            )
            .map_err(|_| SettingsError::Invalid("context and output capacity are inconsistent"))?;
            if external.context_tokens > i64::MAX as u64 {
                return Err(SettingsError::Invalid(
                    "context capacity exceeds the supported range",
                ));
            }
            if let Some(auth) = &external.auth {
                auth.validate()?;
            }
        }
        if let ExecutionSettings::ManagedOmlx(managed) = &self.execution {
            managed.validate()?;
        }
        if let ExecutionSettings::ManagedLlamaCpp(managed) = &self.execution {
            managed.validate()?;
        }
        Ok(())
    }

    /// Preflight the managed configuration before changing a service registration.
    pub fn managed_omlx_plan(
        &self,
        config_dir: &Path,
        exec_helper: PathBuf,
    ) -> SettingsResult<Option<crate::engine::omlx::ManagedOmlxPlan>> {
        self.validate()?;
        let ExecutionSettings::ManagedOmlx(managed) = &self.execution else {
            return Ok(None);
        };
        crate::engine::omlx::ManagedOmlxPlan::new(self, managed, config_dir, exec_helper).map(Some)
    }

    pub fn execution_config(
        &self,
        exec_helper: PathBuf,
        mode: CredentialMode,
    ) -> SettingsResult<Option<ExecutionConfig>> {
        self.execution_config_with_environment(exec_helper, mode, |name| std::env::var(name).ok())
    }

    /// Embedders can provide an explicit foreground credential environment.
    /// Service mode rejects environment references regardless of this lookup.
    pub fn execution_config_with_environment(
        &self,
        exec_helper: PathBuf,
        mode: CredentialMode,
        lookup: impl FnOnce(&str) -> Option<String>,
    ) -> SettingsResult<Option<ExecutionConfig>> {
        self.validate()?;
        let external = match &self.execution {
            ExecutionSettings::ExternalQwen(external) => external,
            ExecutionSettings::JournalOnly => return Ok(None),
            ExecutionSettings::ManagedOmlx(_) | ExecutionSettings::ManagedLlamaCpp(_) => {
                return Err(SettingsError::Invalid(
                    "managed inference must be started by the daemon",
                ));
            }
        };
        let mut endpoint = external.endpoint_config()?;
        if let Some(auth) = &external.auth {
            endpoint = endpoint.with_api_key(auth.resolve(mode, lookup)?);
        }
        if !exec_helper.is_absolute() || !exec_helper.is_file() {
            return Err(SettingsError::Invalid(
                "execution helper must be an existing absolute file",
            ));
        }
        let backend =
            BackendModels::external(external, &crate::capacity::host::HostFacts::detect());
        let mut config =
            ExecutionConfig::for_backend(endpoint, backend, exec_helper).map_err(|_| {
                SettingsError::Invalid("execution configuration could not be constructed")
            })?;
        config.inference_slots = external.inference_slots;
        config.max_active_runs = external.max_active_runs;
        self.apply_execution_preferences(&mut config, external.replay_thinking);
        Ok(Some(config))
    }

    /// The models a daemon started from these settings lists, for a client
    /// that finds no daemon. Nothing starts and no credential is resolved. A
    /// capacity receipt in the state directory lowers the ceilings as it
    /// does when the daemon starts or, for a managed engine, when it next
    /// launches. Managed engines include verified installations beside
    /// the configured model. A daemon started with
    /// endpoint options instead of saved settings lists its own models.
    pub fn chat_model_catalog(
        &self,
        paths: &crate::RuntimePaths,
    ) -> SettingsResult<quip_types::ChatModelCatalog> {
        self.chat_model_catalog_on(paths, &crate::capacity::host::HostFacts::detect())
    }

    /// Read the catalog and its cached GPU selection from one host snapshot.
    pub(crate) fn chat_model_catalog_on(
        &self,
        paths: &crate::RuntimePaths,
        host: &crate::capacity::host::HostFacts,
    ) -> SettingsResult<quip_types::ChatModelCatalog> {
        self.validate()?;
        let state_dir = paths.state.as_path();
        let gpus = crate::capacity::host::GpuFacts::cached_for(self, state_dir, host);
        let target = || crate::capacity::CapacityTarget::for_runtime_on(self, paths, host, &gpus);
        let backend = match &self.execution {
            ExecutionSettings::JournalOnly => return Ok(Default::default()),
            ExecutionSettings::ExternalQwen(external) => BackendModels::external(external, host),
            ExecutionSettings::ManagedOmlx(managed) => {
                let entry = catalog_entry(&managed.model)
                    .ok_or(SettingsError::Invalid("unknown managed oMLX model"))?;
                let others = crate::engine::omlx::installed_models(self, &paths.config, entry.id);
                let mut launch = target();
                if let Some(target) = &mut launch
                    && let Some(plan) = &self.capacity.plan
                    && let Ok(rows) = plan.validate_rows(&self.execution)
                    && rows
                        .resolve(state_dir, &target.lookup(state_dir), !others.is_empty())
                        .is_ok()
                {
                    // Limit the listing to the checked window while the
                    // ordinary receipt remains the source of its measurement.
                    target.configured = rows.window;
                    target.automatic = false;
                    target.fallback = rows.window;
                    target.instances = crate::capacity::InstancePolicy::Pinned(1);
                }
                BackendModels::omlx(entry)
                    .launching(launch)
                    .serving(others.into_iter().map(|model| {
                        let target =
                            crate::capacity::CapacityTarget::omlx_other(managed, model, host);
                        (model.to_owned(), target)
                    }))
            }
            ExecutionSettings::ManagedLlamaCpp(managed) => {
                let entry = catalog_entry(&managed.model)
                    .ok_or(SettingsError::Invalid("unknown Linux model"))?;
                let build = crate::engine::linux_provision::Build::for_state(state_dir, entry);
                let others = quip_models::catalog::MODEL_CATALOG
                    .iter()
                    .filter(|other| other.id != entry.id && build.supports(other))
                    .filter_map(|other| {
                        let location = self
                            .model_storage
                            .destination(&paths.config, other.id)
                            .ok()?;
                        let weights = crate::engine::llama_weights::verified_weights(
                            &paths.config,
                            other.id,
                            &location,
                        )
                        .ok()?;
                        let settings = ManagedLlamaSettings {
                            model: other.id.to_owned(),
                            ..managed.clone()
                        };
                        let target = crate::capacity::CapacityTarget::llama_on_build(
                            &settings,
                            weights.tier,
                            build,
                            host,
                            self.capacity.allow_partial_offload,
                            &gpus,
                        )?;
                        Some((settings.model, Some(target)))
                    });
                BackendModels::llama(managed, entry)
                    .launching(target())
                    .serving(others)
            }
        };
        backend
            .catalog(state_dir, self, host)
            .map_err(|_| SettingsError::Invalid("execution configuration could not be constructed"))
    }

    pub(crate) fn apply_execution_preferences(
        &self,
        config: &mut ExecutionConfig,
        replay_thinking: bool,
    ) {
        config.custom_system_prompt = self.system_prompt.as_str().into();
        config.security = self.security;
        config.agents = self.agents;
        config.tools = self.tools.clone();
        config.agents_from_settings = true;
        config.request_options.replay_thinking = replay_thinking;
        config.policy.replay_thinking = replay_thinking;
        // Live settings replace these at each turn; a daemon without them
        // keeps the values it started with.
        config.policy = config.policy.with_overrides(self.context.into());
        config.thinking = self.thinking.clone();
        config.request_options.block_images = self.images.block_images;
        config.retry = self.retry.policy();
        config.skill_settings = self.skills.skill_settings();
        config.providers = self.providers.clone();
        config.lightpanda =
            self.lightpanda_executable
                .clone()
                .map(|executable| crate::LightpandaConfig {
                    executable,
                    idle_timeout: std::time::Duration::from_secs(
                        self.lightpanda_idle_timeout_seconds,
                    ),
                });
    }
}

impl ExternalQwenSettings {
    pub(crate) fn models(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.model.as_str())
            .chain(self.additional_models.iter().map(String::as_str))
    }

    fn endpoint_config(&self) -> SettingsResult<EndpointConfig> {
        let mut endpoint = EndpointConfig::new(&self.endpoint)
            .map_err(|_| SettingsError::Invalid("invalid chat endpoint"))?;
        if let Some(tokenizer) = &self.tokenizer_endpoint {
            endpoint = endpoint
                .with_tokenizer_endpoint(tokenizer)
                .map_err(|_| SettingsError::Invalid("invalid tokenizer endpoint"))?;
        }
        Ok(endpoint)
    }
}

impl AuthReference {
    fn validate(&self) -> SettingsResult<()> {
        match self {
            Self::Environment { name } => {
                if name.is_empty()
                    || name.len() > 128
                    || !name.bytes().enumerate().all(|(index, byte)| {
                        byte == b'_'
                            || byte.is_ascii_alphabetic()
                            || (index != 0 && byte.is_ascii_digit())
                    })
                {
                    return Err(SettingsError::Credential("invalid environment reference"));
                }
            }
            Self::File { path } => {
                if !path.is_absolute() || path.as_os_str().len() > 4096 {
                    return Err(SettingsError::Credential(
                        "credential file requires a bounded absolute path",
                    ));
                }
            }
        }
        Ok(())
    }
    fn resolve(
        &self,
        mode: CredentialMode,
        lookup: impl FnOnce(&str) -> Option<String>,
    ) -> SettingsResult<String> {
        let value = match self {
            Self::Environment { .. } if mode == CredentialMode::Service => {
                return Err(SettingsError::Credential(
                    "environment references are foreground-only; configure a private credential file for a service",
                ));
            }
            Self::Environment { name } => lookup(name).ok_or(SettingsError::Credential(
                "configured environment credential is missing or not UTF-8",
            ))?,
            Self::File { path } => filesystem::credential(path)?,
        };
        if value.is_empty() || value.len() > 8192 || value.chars().any(char::is_control) {
            return Err(SettingsError::Credential(
                "credential must be nonempty, bounded, and contain no control characters",
            ));
        }
        Ok(value)
    }
}

impl fmt::Debug for Settings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Settings")
            .field("schema_version", &self.schema_version)
            .field("revision", &self.revision)
            .field("execution", &self.execution)
            .field("system_prompt", &"[redacted]")
            .field("skills", &"[configured]")
            .field("lightpanda", &self.lightpanda)
            .finish()
    }
}
impl ExecutionSettings {
    /// The mode as `[execution] mode` names it, such as `managed_omlx`.
    pub fn mode(&self) -> &'static str {
        match self {
            Self::JournalOnly => "journal_only",
            Self::ExternalQwen(_) => "external_qwen",
            Self::ManagedOmlx(_) => "managed_omlx",
            Self::ManagedLlamaCpp(_) => "managed_llama_cpp",
        }
    }

    pub fn managed_model(&self) -> Option<&str> {
        match self {
            Self::ManagedOmlx(managed) => Some(&managed.model),
            Self::ManagedLlamaCpp(managed) => Some(&managed.model),
            _ => None,
        }
    }

    /// How the managed llama.cpp profile chooses its GPU, or the default
    /// options, which allow only a qualified GPU, for any other backend.
    pub fn gpu_options(&self) -> crate::capacity::host::EligibilityOptions {
        match self {
            Self::ManagedLlamaCpp(managed) => managed.gpu_options(),
            _ => Default::default(),
        }
    }
}

impl fmt::Debug for ExecutionSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::JournalOnly => "JournalOnly",
            Self::ExternalQwen(_) => "ExternalQwen([redacted])",
            Self::ManagedOmlx(_) => "ManagedOmlx([configured])",
            Self::ManagedLlamaCpp(_) => "ManagedLlamaCpp([configured])",
        })
    }
}
impl fmt::Debug for ExternalQwenSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ExternalQwenSettings([redacted])")
    }
}
impl fmt::Debug for AuthReference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Environment { .. } => "Environment([redacted])",
            Self::File { .. } => "File([redacted])",
        })
    }
}
impl fmt::Debug for SettingsSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SettingsSnapshot")
            .field("stamp", &self.stamp)
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capacity::{
        CapacityReceipt, CapacityTarget,
        host::{GpuFacts, HostFacts, PlatformFacts},
        write_receipt,
    };

    #[test]
    fn offline_linux_catalog_uses_verified_files_and_each_models_own_capacity() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let paths = crate::RuntimePaths::new(root.join("state"), root.join("config")).unwrap();
        SettingsStore::open(&paths.config).unwrap();
        let host = HostFacts {
            os: "linux".into(),
            arch: "x86_64".into(),
            platform: PlatformFacts::Linux(Default::default()),
        };
        let mut settings = Settings {
            execution: ExecutionSettings::ManagedLlamaCpp(Default::default()),
            ..Settings::default()
        };
        let primary = "qwen4-abliterated";
        let other = "qwen4-standard";
        let dir = root.join("second model");
        settings
            .model_storage
            .locations
            .insert(other.into(), dir.clone());
        let catalog = |settings: &Settings| settings.chat_model_catalog_on(&paths, &host).unwrap();
        let install = |model: &str, tokens| {
            let mut chosen = settings.clone();
            let ExecutionSettings::ManagedLlamaCpp(managed) = &mut chosen.execution else {
                unreachable!()
            };
            managed.model = model.into();
            let location = chosen
                .model_storage
                .destination(&paths.config, model)
                .unwrap();
            crate::engine::llama_weights::sparse_verified_fixture(&paths.config, model, &location);
            let target = CapacityTarget::for_installation_on(
                &chosen,
                &paths.config,
                &host,
                &GpuFacts::unread(&host),
            )
            .unwrap();
            write_receipt(
                &paths.state,
                &CapacityReceipt::new(target.profile, tokens, 1, "fixture"),
            )
            .unwrap();
            chosen
        };

        install(primary, 65_536);
        assert_eq!(catalog(&settings).models.len(), 1);
        let switched = install(other, 131_072);
        for (config, expected) in [
            (&settings, [(primary, 65_536), (other, 131_072)]),
            (&switched, [(other, 131_072), (primary, 65_536)]),
        ] {
            let rows = catalog(config);
            assert_eq!(rows.default_model.as_deref(), Some(expected[0].0));
            assert_eq!(rows.models.len(), 2);
            for (model, (id, tokens)) in rows.models.iter().zip(expected) {
                assert_eq!(model.id, id);
                assert_eq!(model.context_tokens, tokens);
                assert_eq!(u64::from(model.output_tokens), tokens / 8);
                let local = model.local.as_ref().unwrap();
                assert_eq!(local.receipt, quip_types::LocalReceipt::Measured);
                assert!(!local.resident);
            }
        }
        // A shared 1M launch pin does not qualify the other model for
        // 1M, even with partial offload, which can exceed a measurement.
        let mut pinned = switched;
        let ExecutionSettings::ManagedLlamaCpp(managed) = &mut pinned.execution else {
            unreachable!()
        };
        managed.context_tokens = Some(1_048_576);
        pinned.capacity.allow_partial_offload = true;
        let rows = catalog(&pinned);
        assert_eq!(rows.default_model.as_deref(), Some(other));
        for row in rows.models {
            assert_eq!(row.context_tokens, 524_288);
        }

        // A capacity receipt alone cannot restore a missing installation.
        std::fs::rename(&dir, root.join("removed")).unwrap();
        assert_eq!(catalog(&settings).models.len(), 1);
    }
}
