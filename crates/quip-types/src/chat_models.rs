mod reduction;
pub use reduction::ContextReduction;

use crate::{DisplayProfile, Revision, SessionId, TimestampMs};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningLevel {
    Off,
    Low,
    #[default]
    High,
    Xhigh,
}

impl ReasoningLevel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Low => "low",
            Self::High => "high",
            Self::Xhigh => "xhigh",
        }
    }

    /// Qwen's reasoning overrides preserve the base top_k.
    pub const fn sampling(self) -> Sampling {
        match self {
            Self::Off => Sampling {
                temperature: 0.7,
                top_p: 0.8,
                top_k: Some(20),
            },
            Self::Low | Self::High | Self::Xhigh => Sampling {
                temperature: 1.0,
                top_p: 0.95,
                top_k: Some(20),
            },
        }
    }
}

/// How an external model counts image prompt tokens (EP §5.5, interchange
/// S9). It says only how an image is charged; whether a model takes images at
/// all is [`ChatModel::images`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageTier {
    /// Claude 4.7 and later: fit 2576 px and 4,784 tokens. Also the bound for a
    /// Claude model Quip does not know.
    AnthropicHighRes,
    /// Other Claude models: fit 1568 px and 1,568 tokens.
    AnthropicStandard,
    /// OpenAI Responses models. Interchange's first copy of this enum spelled
    /// it `open_ai`, which is still read.
    #[serde(rename = "openai", alias = "open_ai")]
    OpenAi,
}

/// The seven thinking levels, from least to most effort. Quip offers a
/// subset as [`ReasoningLevel`], and external models offer efforts;
/// [`ThinkingLevel::clamp`] and [`ThinkingLevel::clamp_by`] map onto
/// them. The wire form is the lowercase name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingLevel {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl ThinkingLevel {
    /// Every level, from least to most effort.
    pub const ALL: [Self; 7] = [
        Self::Off,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::Xhigh,
        Self::Max,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }

    /// Exact names only: names are lowercase and case-sensitive.
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|level| level.as_str() == text)
    }

    /// The Quip level with the same name, if Quip has one.
    pub const fn reasoning(self) -> Option<ReasoningLevel> {
        match self {
            Self::Off => Some(ReasoningLevel::Off),
            Self::Low => Some(ReasoningLevel::Low),
            Self::High => Some(ReasoningLevel::High),
            Self::Xhigh => Some(ReasoningLevel::Xhigh),
            Self::Minimal | Self::Medium | Self::Max => None,
        }
    }

    /// The nearest level a model offers, as the upstream `clampThinkingLevel`:
    /// the requested level, else the first offered level above it, else the
    /// nearest below it. A model that offers no levels has no thinking
    /// setting, so the result is `None`.
    pub fn clamp(self, offered: &[ReasoningLevel]) -> Option<ReasoningLevel> {
        self.clamp_by(offered, |level| Some(Self::from(*level)))
            .copied()
    }

    /// [`ThinkingLevel::clamp`] over any list of settings, such as an
    /// external model's efforts: `level` names the thinking level each setting
    /// stands for, and settings without one are never chosen. The first
    /// setting for the chosen level wins. `None` when no setting has a level.
    pub fn clamp_by<T>(self, offered: &[T], level: impl Fn(&T) -> Option<Self>) -> Option<&T> {
        let requested = self as usize;
        let setting = |candidate: &Self| {
            offered
                .iter()
                .find(|setting| level(setting) == Some(*candidate))
        };
        Self::ALL[requested..]
            .iter()
            .find_map(setting)
            .or_else(|| Self::ALL[..requested].iter().rev().find_map(setting))
    }
}

impl From<ReasoningLevel> for ThinkingLevel {
    fn from(level: ReasoningLevel) -> Self {
        match level {
            ReasoningLevel::Off => Self::Off,
            ReasoningLevel::Low => Self::Low,
            ReasoningLevel::High => Self::High,
            ReasoningLevel::Xhigh => Self::Xhigh,
        }
    }
}

impl std::fmt::Display for ThinkingLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The diagnostic for an unknown thinking level.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "Invalid thinking level \"{0}\". Valid values: off, minimal, low, medium, high, xhigh, max"
)]
pub struct InvalidThinkingLevel(pub String);

impl std::str::FromStr for ThinkingLevel {
    type Err = InvalidThinkingLevel;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text).ok_or_else(|| InvalidThinkingLevel(text.to_owned()))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sampling {
    pub temperature: f64,
    pub top_p: f64,
    pub top_k: Option<u32>,
}

/// Opt-in monitoring of one saved parent chat by its current model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObserverSettings {
    pub enabled: bool,
    /// Maximum share of the selected context window, from 1 through 50.
    pub context_percent: u8,
}

impl Default for ObserverSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            context_percent: 10,
        }
    }
}

/// Per-chat overrides. An empty scope lets model cycling use every available model.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatModelPreferences {
    pub revision: Revision,
    pub model: Option<String>,
    /// The route selected with a child model. Absent for older chats.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_route: Option<Box<crate::AgentModelRoute>>,
    pub thinking: Option<ReasoningLevel>,
    /// Requested per-chat context ceiling. `None` follows the effective
    /// ceiling of the backend generation that serves the chat. A value above
    /// a later, smaller ceiling stays saved. A managed chat must confirm
    /// the reduction before its next request can use the smaller size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    pub scoped_models: Vec<String>,
    /// Thinking levels that model cycling applies with particular scoped
    /// models, as `--models a:high` gives them. Every key is in `scoped_models`.
    /// Each level is stored as requested and clamped to its model's levels
    /// or efforts where it applies, when cycling. Omitted
    /// when empty, so older binaries ignore it; one that rewrites the record
    /// drops it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub scoped_thinking: BTreeMap<String, ThinkingLevel>,
    /// The effort an external model uses: one of its
    /// [`ExternalModelInfo::efforts`]. `None` uses the effort
    /// `[thinking.models]` saves for the model when the model offers it, else
    /// the model's default. Local models ignore it. Omitted when `None`, so
    /// older binaries ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Requested context ceilings for external models, keyed by internal
    /// model id. Each value was one of that model's [`ModelContext::choices`]
    /// when it was set; a missing entry uses the model's default. Local models
    /// keep using `context_tokens`. Omitted when empty.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub context_by_model: BTreeMap<String, u64>,
    /// Whether to encourage side agents in this chat. `None` follows
    /// the live agent settings. Children start without this override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encourage_side_agents: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatModel {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub thinking_levels: Vec<ReasoningLevel>,
    /// The largest context a chat on this model can use: the daemon's
    /// effective ceiling, which a per-chat ceiling can only lower. Zero from
    /// daemons older than this field.
    #[serde(default)]
    pub context_tokens: u64,
    /// The most output tokens one request may ask for. Zero from older daemons.
    #[serde(default)]
    pub output_tokens: u32,
    /// Whether the model accepts image input. False from older daemons.
    #[serde(default)]
    pub images: bool,
    /// The row label and search key when it differs from `id`, such as
    /// `claude-opus-5-5` for `claude/claude-opus-5-5`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_id: Option<String>,
    /// This model's own context choices. `None` from older daemons, whose
    /// clients use the chat-level fields of [`ChatModelState`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ModelContext>,
    /// Set for a model that a Claude or Codex endpoint serves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<ExternalModelInfo>,
    /// Set for a model the daemon's managed engine serves: where its
    /// context ceiling comes from and whether the engine has it loaded.
    /// `None` from older daemons and for every other model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<LocalModelInfo>,
}

/// What a row of the managed engine's model knows about it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalModelInfo {
    /// Where the model's context ceiling comes from.
    pub receipt: LocalReceipt,
    /// The engine has the model loaded, or is loading it, so a request on
    /// it starts without a load. The engine loads one model at a time, and
    /// a model loads at its first request.
    pub resident: bool,
    /// Live observation for the chat footer. A relative interval keeps
    /// the countdown independent of the terminal's wall clock over SSH.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub load: Option<ModelLoad>,
    /// Live limits on simultaneous requests. An older daemon or a
    /// model without a shared pool omits this.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pool: Option<PoolStatus>,
    /// Ordinary context sizes for a child using this model. Absent on
    /// older daemons and when the worker cannot size a new request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub child_windows: Option<ChildWindows>,
    /// Limit on simultaneous requests at the time of the model query.
    /// Other chats can already occupy part or all of this capacity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_plan: Option<RequestPlan>,
}

/// How the serving engine divides context among requests. The selected
/// chat window and the worker's total budget can differ substantially.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RequestPlan {
    /// Context tokens come from one pool.
    Shared { requests: u32, tokens: u64 },
    /// Each request occupies a whole row, even with a smaller context.
    Fixed { requests: u32, tokens: u64 },
    /// Independent workers each have their own window.
    Copies { requests: u32, tokens: u64 },
    /// Only the maximum number of concurrent requests is known.
    Limit { requests: u32 },
}

/// Window sizes in tokens. A child has its own prompt and does not
/// inherit the parent's context pin. Registration checks the sizes again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildWindows {
    pub minimum: u64,
    /// Absent when the default would be too small for the saved prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automatic: Option<u64>,
    pub maximum: u64,
}

/// Managed model status. A deadline is the next idle check. Only the
/// engine can confirm that the worker actually released the weights.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ModelLoad {
    Unloaded,
    Loading,
    Active,
    Loaded,
    Idle {
        remaining_ms: u64,
    },
    /// The backend controls eviction and has not confirmed it to Quip.
    IdleExpired,
    Unloading,
    Checking,
}

/// The current shared pool, independent of each chat's token ceiling.
/// Existing model refreshes can observe a change without polling the
/// journal for a full probe status.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PoolStatus {
    pub waiting_for_idle: bool,
    pub max_requests: Option<usize>,
}

impl PoolStatus {
    /// A wait takes priority until the engine confirms cancellation.
    pub fn notice(self) -> Option<String> {
        if self.waiting_for_idle {
            return Some(
                "Waiting for the engine to release cancelled work. Some requests may queue.".into(),
            );
        }
        self.max_requests.map(|limit| {
            if limit == 1 {
                "Memory pressure limited Quip to one request at a time. Chat context is unchanged.".into()
            } else {
                format!("Memory pressure limited Quip to {limit} simultaneous requests. Chat context is unchanged.")
            }
        })
    }
}

/// Where a managed model's context ceiling comes from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalReceipt {
    /// A capacity measurement of the model on this host.
    Measured,
    /// No measurement applies: the configured ceiling, or the conservative
    /// fallback of an automatic one, until a probe measures the model.
    #[default]
    Fallback,
    /// A source from a later daemon.
    #[serde(other)]
    Unknown,
}

impl ChatModel {
    /// The label a model row shows.
    pub fn label(&self) -> &str {
        self.display_id.as_deref().unwrap_or(&self.id)
    }
}

/// One managed request's full window, including generation and reasoning.
/// An explicit choice at this size is distinct from automatic sizing.
pub const FULL_CONTEXT_TOKENS: u64 = 1_048_576;
/// The full-window trial leaves this much room for the reply, including reasoning.
pub const FULL_CONTEXT_OUTPUT: u32 = 32_768;
/// Smallest input that reproduces the cold full-window qualification.
pub const FULL_CONTEXT_MIN_INPUT: u64 = 1_014_927;
/// Maximum input with the full output budget, including all framing and tools.
pub const FULL_CONTEXT_MAX_INPUT: u64 = FULL_CONTEXT_TOKENS - FULL_CONTEXT_OUTPUT as u64;

/// A model's selectable context ceilings. `choices` ascend and end at
/// [`ChatModel::context_tokens`]; `default` is one of them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelContext {
    pub choices: Vec<u64>,
    pub default: u64,
    /// Why the choices and default are what they are, for the panel's hint.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

impl ModelContext {
    /// The ceiling a request uses: `requested` when it is a choice, else the
    /// default, clamped to the largest choice not above it.
    pub fn effective(&self, requested: Option<u64>) -> u64 {
        let wanted = requested
            .filter(|value| self.choices.contains(value))
            .unwrap_or(self.default);
        self.choices
            .iter()
            .copied()
            .filter(|&choice| choice <= wanted)
            .max()
            .or_else(|| self.choices.first().copied())
            .unwrap_or(wanted)
    }
}

/// Which external provider serves a model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalProviderId {
    Claude,
    Codex,
}

impl ExternalProviderId {
    /// The reserved id prefix and settings key, such as `claude`.
    pub const fn key(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    /// The badge text, such as `Claude`.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::Codex => "Codex",
        }
    }

    /// The provider whose reserved prefix begins `model`, a model id as a
    /// reply records it, such as `claude/claude-opus-5-5`.
    pub fn of_model(model: &str) -> Option<Self> {
        [Self::Claude, Self::Codex].into_iter().find(|provider| {
            model
                .strip_prefix(provider.key())
                .is_some_and(|rest| rest.starts_with('/'))
        })
    }
}

/// How an endpoint charges for requests, as far as Quip can tell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Billing {
    /// Per-token API billing, such as `api.anthropic.com` with an API key.
    Metered,
    /// A gateway or other host whose billing Quip cannot see.
    #[default]
    Unknown,
    /// No charge to the user, such as a local Codex provider.
    Free,
}

/// One effort an external model offers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffortOption {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

/// What a client needs to show and configure a model an external provider
/// serves. Limits stay in [`ChatModel`]: `context_tokens`, `output_tokens`
/// and `images` (EP §6.1).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalModelInfo {
    pub provider_id: ExternalProviderId,
    /// The model id sent on the wire.
    pub wire_model: String,
    /// The provider's context window, which `context_tokens` never exceeds.
    pub api_window: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<EffortOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
    /// How an image is counted; `Some` exactly when [`ChatModel::images`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_tier: Option<ImageTier>,
    #[serde(default)]
    pub billing: Billing,
    /// The endpoint's host, never its path or query.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub endpoint_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    /// A Codex model Quip may not drive yet (Responses Lite or
    /// code-mode-only), listed because `[providers.codex] untested_models`
    /// asks for it (EP §5.3.4).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub untested: bool,
}

impl ExternalModelInfo {
    /// Whether `id` is one of this model's efforts.
    pub fn offers_effort(&self, id: &str) -> bool {
        self.efforts.iter().any(|effort| effort.id == id)
    }
}

/// Whether an external provider serves a chat (EP §6.2, §6.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderState {
    /// Its models are listed and route.
    Ready,
    /// Enabled but unusable; the status's code and guidance say why.
    Unavailable,
    /// Off in settings, or `auto` with nothing configured.
    Disabled,
    /// A state a newer daemon reports.
    #[serde(other)]
    Unknown,
}

/// One credential header a provider fills, as labels: never a value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialSlot {
    /// `authorization` (a Bearer token) or `x-api-key`.
    pub header: String,
    /// The variable it comes from, such as `ANTHROPIC_AUTH_TOKEN`.
    pub source: String,
    /// Where that variable is set, such as `user settings env`.
    pub layer: String,
}

impl CredentialSlot {
    /// `Bearer token` or `API key`.
    pub fn kind(&self) -> &'static str {
        if self.header == "x-api-key" {
            "API key"
        } else {
            "Bearer token"
        }
    }

    /// `Bearer token (ANTHROPIC_AUTH_TOKEN, user settings env)`.
    pub fn label(&self) -> String {
        format!("{} ({}, {})", self.kind(), self.source, self.layer)
    }
}

/// One external provider's status for a chat, as labels only (EP §6.2,
/// §6.5): what `/login` and the model panel's status line show.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderStatus {
    pub provider_id: ExternalProviderId,
    pub state: ProviderState,
    /// The reason code when unavailable, such as
    /// `claude.no_usable_credential`. A disabled provider says why it is
    /// hidden: `claude.disabled` (or `codex.disabled`) when it is off in
    /// settings, else what `auto` found missing. Older daemons leave it
    /// empty for a disabled provider.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub code: String,
    /// The guidance for `code` (EP §4.5).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub guidance: String,
    /// The credential headers a ready provider fills.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credentials: Vec<CredentialSlot>,
    /// A ready endpoint's host, never its path or query; `Codex pipe` for a
    /// provider served through the user's Codex daemon.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub endpoint: String,
    /// Set when the provider's requests go through a transport other than
    /// its API, or would but can't (CP §3): which, with what login, and the
    /// plan usage it reported. Older daemons omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<ProviderTransport>,
}

/// The reason codes of a provider status made while a CLI query was still
/// running: `claude.checking_login` (`claude auth status`),
/// `claude.checking_cli` (`claude --version`) and `codex.checking_cli`
/// (`codex --version` or its bundled catalog). They are short states, not
/// failures: the next listing has the answer. Under `auto` the provider is
/// [`ProviderState::Disabled`] meanwhile, under `on` it is
/// [`ProviderState::Unavailable`].
pub const CHECKING_CODES: [&str; 3] = [
    "claude.checking_login",
    "claude.checking_cli",
    "codex.checking_cli",
];

impl ProviderStatus {
    /// Whether the status is a short state while a CLI query runs
    /// ([`CHECKING_CODES`]).
    pub fn is_checking(&self) -> bool {
        CHECKING_CODES.contains(&self.code.as_str())
    }
}

/// How a provider's requests travel when not straight to its API, as labels
/// (CP §3.2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderTransport {
    /// `codex-pipe` or `claude-session`.
    pub transport: String,
    /// The login kind. For `codex-pipe`: `chatgpt`, `api_key_login`,
    /// `token_login` or `forced`. For `claude-session`: the Claude-session
    /// login kind, such as `subscription` or `setup_token`, or
    /// `gateway_refused` when a custom endpoint refuses Quip's direct
    /// requests and its chats go through the claude CLI session instead.
    pub kind: String,
    /// The login as a label, such as `ChatGPT login (plus)`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub login: String,
    /// The plan's usage windows, once the provider reported them (CP
    /// §11.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_usage: Option<PlanUsage>,
}

/// A plan's usage windows, in percent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanUsage {
    /// The short window's, such as five hours.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_percent: Option<u8>,
    /// The long window's, such as a week.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary_percent: Option<u8>,
}

impl PlanUsage {
    /// The text `/login` and `/model` add after the login: `plan 12%/40%`,
    /// `plan 12%`, or `None` without a figure.
    pub fn label(&self) -> Option<String> {
        match (self.primary_percent, self.secondary_percent) {
            (Some(primary), Some(secondary)) => Some(format!("plan {primary}%/{secondary}%")),
            (Some(percent), None) | (None, Some(percent)) => Some(format!("plan {percent}%")),
            (None, None) => None,
        }
    }
}

impl ProviderStatus {
    /// The provider's credential, such as `Bearer token
    /// (ANTHROPIC_AUTH_TOKEN, user settings env)`; slots join with `and`.
    pub fn credential_label(&self) -> String {
        self.credentials
            .iter()
            .map(CredentialSlot::label)
            .collect::<Vec<_>>()
            .join(" and ")
    }

    /// Whether the provider is off in Quip's settings, as opposed to hidden
    /// by `auto` because nothing is configured.
    pub fn off_in_settings(&self) -> bool {
        self.state == ProviderState::Disabled
            && self.code == format!("{}.disabled", self.provider_id.key())
    }

    /// How the provider authenticates, for `/login`'s tag (EP §6.5): from
    /// the slots a ready provider fills, or from the reason an unusable one
    /// names. `None` when there is no credential to describe: a provider
    /// that needs none, nothing configured, or a reason about something
    /// else.
    pub fn auth(&self) -> Option<ProviderAuth> {
        // Through the Codex pipe the login is Codex's own.
        if let Some(transport) = &self.transport {
            match transport.kind.as_str() {
                "chatgpt" | "token_login" => return Some(ProviderAuth::Subscription),
                "api_key_login" => return Some(ProviderAuth::ApiKey),
                _ => {}
            }
        }
        if self.state == ProviderState::Ready {
            if self.credentials.is_empty() {
                return None;
            }
            // A ready provider never sends a subscription credential: the
            // resolver refuses those.
            let command = self
                .credentials
                .iter()
                .any(|slot| COMMAND_SOURCES.contains(&slot.source.as_str()));
            return Some(if command {
                ProviderAuth::Account
            } else {
                ProviderAuth::ApiKey
            });
        }
        let (_, reason) = self.code.split_once('.')?;
        Some(match reason {
            "subscription"
            | "subscription_gateway"
            | "setup_token"
            | "oauth_shaped_token"
            | "chatgpt"
            | "chatgpt_token"
            | "chatgpt_backend"
            | "token_login"
            // The provider needs Codex's own login, which is a ChatGPT login
            // unless `codex login status` says otherwise.
            | "needs_codex_login"
            | "not_logged_in" => ProviderAuth::Subscription,
            "keychain_key" | "api_key_login" | "missing_env_key" => ProviderAuth::ApiKey,
            "helper_relative"
            | "helper_failed"
            | "helper_not_yet"
            | "profile_not_yet"
            | "auth_command_not_yet"
            | "ant_missing"
            | "ant_failed"
            | "profile_unreadable"
            | "profile_unconfirmed"
            | "federation_incomplete"
            | "command_no_home"
            | "auth_command_failed" => ProviderAuth::Account,
            _ => return None,
        })
    }
}

/// The slot sources whose value a command prints: `apiKeyHelper`, the `ant`
/// CLI's token, and a Codex provider's `[auth]` command.
const COMMAND_SOURCES: [&str; 3] = ["apiKeyHelper", "ant", "auth.command"];

/// How a provider authenticates, as `/login` tags it (EP §6.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProviderAuth {
    /// An API key or a bearer token, from the environment or settings.
    ApiKey,
    /// A credential a command prints: `apiKeyHelper`, an Anthropic profile's
    /// `ant` token, or a Codex `[auth]` command.
    Account,
    /// A Claude subscription or a ChatGPT login, or a Codex provider that
    /// needs Codex's own login.
    Subscription,
}

impl ProviderAuth {
    /// The tag text: `API key`, `account` or `subscription`.
    pub const fn label(self) -> &'static str {
        match self {
            Self::ApiKey => "API key",
            Self::Account => "account",
            Self::Subscription => "subscription",
        }
    }
}

/// One provider's explicit checks for a chat (EP §6.5, §8.2), as `/login`'s
/// detail panel shows them: labels only, never a value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCheckReport {
    pub session_id: SessionId,
    pub provider: ExternalProviderId,
    /// Where the endpoint, credential and default model come from, as
    /// `quip provider show` names them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provenance: Vec<ProviderField>,
    /// `quip provider check`'s lines, in its order: the CLI and its version,
    /// the credential, the CLI's own cross-check, reachability, then
    /// notices.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<ProviderCheckLine>,
    pub checked_at: TimestampMs,
}

/// One `name  value` line of a provider's provenance. A continuation line,
/// such as a second credential slot, has an empty name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderField {
    pub name: String,
    pub value: String,
}

/// One check, as `quip provider check` prints it: `[level] name  detail`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCheckLine {
    /// Such as `providers.claude.reachable`.
    pub name: String,
    pub level: CheckLevel,
    pub detail: String,
}

/// How a check went.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckLevel {
    Ok,
    Notice,
    Failed,
    /// A level a newer daemon reports.
    #[serde(other)]
    Unknown,
}

/// Why a run stopped before its first model request: the provider of the
/// chat's model is unusable (EP §6.11, §9.4). A blocked run's reason holds
/// it as `provider_unavailable: <code>. <guidance>`, which print, JSON and
/// RPC clients read back with [`ProviderUnavailable::parse`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderUnavailable<'a> {
    /// The reason code, such as `claude.disabled`.
    pub code: &'a str,
    /// The guidance, which names labels only.
    pub guidance: &'a str,
}

impl<'a> ProviderUnavailable<'a> {
    /// The prefix of a blocked run's reason.
    pub const PREFIX: &'static str = "provider_unavailable: ";

    /// The code and guidance of a `provider_unavailable` reason, or `None`
    /// for any other reason. A code is lowercase ASCII words joined by `.`
    /// or `_`.
    pub fn parse(reason: &'a str) -> Option<Self> {
        let rest = reason.strip_prefix(Self::PREFIX)?;
        let (code, guidance) = match rest.split_once(". ") {
            Some((code, guidance)) => (code, guidance),
            None => (rest.strip_suffix('.').unwrap_or(rest), ""),
        };
        let valid = !code.is_empty()
            && code
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || b"._0123456789".contains(&byte));
        valid.then_some(Self { code, guidance })
    }
}

/// Live defaults for a chat's turns.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatTurnPreferences {
    pub steering: crate::QueueMode,
    pub follow_up: crate::QueueMode,
    pub auto_retry: bool,
    /// The global default, before any chat override. Only daemons that
    /// accept [`ChatModelChange::EncourageSideAgents`] send this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_encourage_side_agents: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatModelState {
    /// Live turn preferences. Absent from older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_preferences: Option<ChatTurnPreferences>,
    pub session_id: SessionId,
    pub preferences: ChatModelPreferences,
    pub models: Vec<ChatModel>,
    /// `display.context_tokens` is the chat's effective ceiling: the requested
    /// value clamped to `context_limit`.
    pub display: DisplayProfile,
    /// The current model's largest window, including a separate 1M choice
    /// when available. Zero when an older daemon omits it.
    #[serde(default)]
    pub context_limit: u64,
    /// Selectable per-chat ceilings in ascending order. The last entry is
    /// `context_limit`. Automatic sizing uses `ModelContext.default`.
    #[serde(default)]
    pub context_choices: Vec<u64>,
    /// Why `context_limit` has its value, such as a configured backend limit
    /// or a dated capacity measurement.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub context_reason: String,
    /// What raising `context_limit` would take, such as a larger configured
    /// backend limit or a new capacity measurement. Empty from older daemons.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub context_hint: String,
    /// `context_limit` is the conservative automatic ceiling of a host
    /// without a capacity measurement, below the configured limit, so a chat
    /// longer than it compacts at its next turn until `quip probe` measures
    /// the host. False from older daemons.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub context_conservative: bool,
    /// The level this chat gets on its current model without a level of its
    /// own: the level saved for that model in `[thinking.models]`, else the
    /// saved `[thinking].default`, else the daemon's default, clamped to the
    /// model's levels as [`ThinkingLevel::clamp`] clamps them, else the model's first level.
    /// `None` when the model offers no levels or the daemon is older than
    /// this field. Daemons from before saved thinking levels send their own
    /// default when the model offers it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_thinking: Option<ReasoningLevel>,
    /// The global default level, which the thinking selector marks
    /// ` · default`: the saved `[thinking].default` as a [`ThinkingLevel`] name, as
    /// saved and unclamped, else the daemon's default. A level this chat's
    /// model lacks marks no level. `None` when the daemon has no default or
    /// is older than this field; omitted when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_default: Option<String>,
    /// The level this chat gets when it switches to each other model without
    /// choosing a level, by model ID, as the daemon's switch rule gives it:
    /// the level saved for that model or the saved default when one applies,
    /// else the chat's own level clamped to the model, else the level the
    /// model gets by default. Models without levels are left out. Empty from
    /// daemons older than this field, which keep the chat's own level on a
    /// model that offers it; omitted when empty.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub switch_thinking: BTreeMap<String, ReasoningLevel>,
    /// Saved efforts that would apply when switching to another external
    /// model by ID. A supported chat effort takes priority. Older daemons
    /// omit this map, so clients fall back to the provider's default.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub switch_effort: BTreeMap<String, String>,
    /// The external providers this chat's configuration resolves, ready or
    /// not, as labels. Empty from older daemons and for a chat without an
    /// environment snapshot.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<ProviderStatus>,
}

/// The models a daemon routes, independent of any chat.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatModelCatalog {
    /// In the daemon's order. Empty when the daemon has no inference backend.
    pub models: Vec<ChatModel>,
    /// The model a chat without a saved model uses.
    pub default_model: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatModelUpdate {
    pub session_id: SessionId,
    pub expected_revision: Revision,
    pub change: ChatModelChange,
}

/// Changes apply to the stored chat preferences with one revision check.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum ChatModelChange {
    Model(String),
    Thinking(ReasoningLevel),
    /// `None` follows the model's default. Since protocol 13, selecting
    /// [`FULL_CONTEXT_TOKENS`] explicitly on a local model keeps that pin
    /// even when the default is the same size.
    Context(Option<u64>),
    /// Also drops the scoped thinking levels of models it removes.
    Scope(Vec<String>),
    /// Replaces the scoped thinking levels. Each model must be in the scope
    /// that results from the whole change, so a batch may set the scope
    /// before or after this. Any thinking level is accepted for any model, as
    /// `--models a:max` is; it is clamped where it applies.
    ScopedThinking(BTreeMap<String, ThinkingLevel>),
    /// Sets the effort of the selected external model; `None` returns to
    /// the effort `[thinking.models]` saves for the model when the model
    /// offers it, else the model's default. Protocol 9 added it, so an older
    /// daemon answers it with a version mismatch.
    Effort(Option<String>),
    /// Override side-agent encouragement for this chat. `None` restores
    /// the global default. Send only when the daemon advertises
    /// [`ChatTurnPreferences::default_encourage_side_agents`].
    EncourageSideAgents(Option<bool>),
    /// Applies several non-batch changes in order as one revision. A thinking
    /// level or effort is validated against the model selected earlier in the
    /// batch.
    Batch(Vec<ChatModelChange>),
}

/// Maximum number of changes accepted in one [`ChatModelChange::Batch`].
pub const MAX_CHAT_MODEL_BATCH: usize = 8;

#[cfg(test)]
mod tests {
    use super::*;

    /// Claude and Codex replies, named with their provider's prefix, keep
    /// the cached part of the prompt apart from their input; a local
    /// model's input holds it.
    #[test]
    fn a_replys_model_says_whether_its_input_holds_the_cache() {
        use crate::TokenUsage;
        assert_eq!(
            ExternalProviderId::of_model("claude/claude-opus-5-5"),
            Some(ExternalProviderId::Claude)
        );
        assert_eq!(
            ExternalProviderId::of_model("codex/gpt-5.5"),
            Some(ExternalProviderId::Codex)
        );
        for local in ["claude-opus-5-5", "claudette/x", "codex", "local-qwen4", ""] {
            assert_eq!(ExternalProviderId::of_model(local), None, "{local}");
        }
        assert!(TokenUsage::cache_apart_for(Some("claude/claude-opus-5-5")));
        assert!(!TokenUsage::cache_apart_for(Some("local-qwen4")));
        assert!(!TokenUsage::cache_apart_for(None));
        let usage = |input, cache_read, cache_write| TokenUsage {
            input,
            output: 41,
            cache_read,
            cache_write,
            generation: None,
        };
        assert_eq!(usage(14, 4_096, 322).prompt(true), 4_432);
        assert_eq!(usage(5_200, 4_096, 0).prompt(false), 5_200);
        // A stream cut short can report the cache before the prompt.
        assert_eq!(usage(0, 50, 0).prompt(false), 50);
        assert_eq!(usage(u64::MAX, 1, 0).prompt(true), u64::MAX);
    }

    #[test]
    fn preferences_and_state_accept_records_written_before_context_ceilings() {
        let preferences: ChatModelPreferences = serde_json::from_str(
            r#"{"revision":3,"model":"local-qwen4","thinking":"low","scoped_models":[]}"#,
        )
        .unwrap();
        assert_eq!(preferences.context_tokens, None);
        assert!(
            !serde_json::to_string(&preferences)
                .unwrap()
                .contains("context_tokens")
        );
        let state: ChatModelState = serde_json::from_value(serde_json::json!({
            "session_id": SessionId::new(),
            "preferences": preferences,
            "models": [],
            "display": {
                "model": "local-qwen4",
                "thinking": "low",
                "context_tokens": 65_536,
                "automatic_compaction": true,
            },
        }))
        .unwrap();
        assert_eq!(state.context_limit, 0);
        assert!(state.context_choices.is_empty());
        assert!(state.context_reason.is_empty());
        assert!(state.context_hint.is_empty());
        assert!(!state.context_conservative);
        assert_eq!(state.default_thinking, None);
        assert_eq!(state.thinking_default, None);
        assert!(state.switch_thinking.is_empty());
        assert!(state.switch_effort.is_empty());
        let wire = serde_json::to_string(&state).unwrap();
        assert!(!wire.contains("thinking_default"));
        assert!(!wire.contains("switch_thinking"));
        assert!(!wire.contains("switch_effort"));
        let mut wire = serde_json::to_value(&state).unwrap();
        for key in [
            "context_reason",
            "context_hint",
            "context_conservative",
            "default_thinking",
        ] {
            assert!(wire.get(key).is_none(), "{key}");
        }
        wire["context_reason"] = serde_json::json!("");
        wire["context_hint"] = serde_json::json!("");
        wire["context_conservative"] = serde_json::json!(false);
        wire["default_thinking"] = serde_json::Value::Null;
        assert_eq!(
            serde_json::from_value::<ChatModelState>(wire).unwrap(),
            state
        );

        let conservative = ChatModelState {
            context_reason: "Awaiting a measurement".into(),
            context_hint: "Run quip probe".into(),
            context_conservative: true,
            default_thinking: Some(ReasoningLevel::Off),
            ..state
        };
        let wire = serde_json::to_value(&conservative).unwrap();
        assert_eq!(wire["context_conservative"], true);
        assert_eq!(
            serde_json::from_value::<ChatModelState>(wire).unwrap(),
            conservative
        );
    }

    #[test]
    fn saved_level_fields_keep_their_spelling_and_older_clients_ignore_them() {
        let state = ChatModelState {
            turn_preferences: None,
            session_id: SessionId::new(),
            preferences: ChatModelPreferences {
                revision: 2,
                thinking: Some(ReasoningLevel::High),
                ..ChatModelPreferences::default()
            },
            models: vec![ChatModel {
                id: "local-qwen4-standard".into(),
                thinking_levels: vec![ReasoningLevel::Off, ReasoningLevel::Low],
                ..ChatModel::default()
            }],
            display: DisplayProfile {
                model: "local-qwen4".into(),
                thinking: "high".into(),
                context_tokens: 65_536,
                automatic_compaction: true,
                context_policy: None,
            },
            context_limit: 65_536,
            context_choices: vec![65_536],
            context_reason: String::new(),
            context_hint: String::new(),
            context_conservative: false,
            default_thinking: Some(ReasoningLevel::High),
            thinking_default: Some("medium".into()),
            switch_thinking: BTreeMap::from([("local-qwen4-standard".into(), ReasoningLevel::Low)]),
            switch_effort: BTreeMap::from([("codex/gpt-5.5".into(), "none".into())]),
            providers: Vec::new(),
        };
        let wire = serde_json::to_value(&state).unwrap();
        assert_eq!(wire["thinking_default"], "medium");
        assert_eq!(
            wire["switch_thinking"],
            serde_json::json!({"local-qwen4-standard": "low"})
        );
        assert_eq!(
            wire["switch_effort"],
            serde_json::json!({"codex/gpt-5.5": "none"})
        );
        assert_eq!(
            serde_json::from_value::<ChatModelState>(wire.clone()).unwrap(),
            state
        );

        /// `ChatModelState` as a client from before these fields has it,
        /// with the same serde attributes.
        #[derive(Debug, PartialEq, Deserialize)]
        struct BeforeSavedLevels {
            session_id: SessionId,
            preferences: ChatModelPreferences,
            models: Vec<ChatModel>,
            display: DisplayProfile,
            #[serde(default)]
            context_limit: u64,
            #[serde(default)]
            context_choices: Vec<u64>,
            #[serde(default)]
            context_reason: String,
            #[serde(default)]
            context_hint: String,
            #[serde(default)]
            default_thinking: Option<ReasoningLevel>,
        }
        let older: BeforeSavedLevels = serde_json::from_value(wire).unwrap();
        assert_eq!(
            older,
            BeforeSavedLevels {
                session_id: state.session_id,
                preferences: state.preferences,
                models: state.models,
                display: state.display,
                context_limit: state.context_limit,
                context_choices: state.context_choices,
                context_reason: state.context_reason,
                context_hint: state.context_hint,
                default_thinking: state.default_thinking,
            }
        );
    }

    #[test]
    fn scoped_thinking_is_optional_and_has_a_stable_wire_form() {
        let older: ChatModelPreferences = serde_json::from_str(
            r#"{"revision":2,"model":null,"thinking":null,"scoped_models":["a","b"]}"#,
        )
        .unwrap();
        assert!(older.scoped_thinking.is_empty());
        assert!(
            !serde_json::to_string(&older)
                .unwrap()
                .contains("scoped_thinking")
        );
        // Levels Quip's local models lack keep their spelling.
        let scoped = ChatModelPreferences {
            scoped_thinking: BTreeMap::from([
                ("a".into(), ThinkingLevel::Medium),
                ("b".into(), ThinkingLevel::Max),
            ]),
            ..older
        };
        let wire = serde_json::to_value(&scoped).unwrap();
        assert_eq!(
            wire["scoped_thinking"],
            serde_json::json!({"a": "medium", "b": "max"})
        );
        assert_eq!(
            serde_json::from_value::<ChatModelPreferences>(wire).unwrap(),
            scoped
        );
        let change = ChatModelChange::Batch(vec![
            ChatModelChange::Scope(vec!["a".into(), "b".into()]),
            ChatModelChange::ScopedThinking(scoped.scoped_thinking.clone()),
        ]);
        let wire = serde_json::to_value(&change).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({"type": "batch", "data": [
                {"type": "scope", "data": ["a", "b"]},
                {"type": "scoped_thinking", "data": {"a": "medium", "b": "max"}},
            ]})
        );
        assert_eq!(
            serde_json::from_value::<ChatModelChange>(wire).unwrap(),
            change
        );
        for level in ThinkingLevel::ALL {
            let wire = serde_json::to_value(level).unwrap();
            assert_eq!(wire, level.as_str());
            assert_eq!(
                serde_json::from_value::<ThinkingLevel>(wire).unwrap(),
                level
            );
        }
        assert!(serde_json::from_str::<ThinkingLevel>(r#""High""#).is_err());
    }

    #[test]
    fn the_catalog_request_and_reply_have_stable_wire_forms() {
        let request = serde_json::to_value(crate::ClientAction::ListChatModels).unwrap();
        assert_eq!(request, serde_json::json!({"type": "list_chat_models"}));
        assert!(matches!(
            serde_json::from_value(request).unwrap(),
            crate::ClientAction::ListChatModels
        ));
        let catalog = ChatModelCatalog {
            models: vec![ChatModel {
                id: "primary".into(),
                context_tokens: 200_000,
                ..ChatModel::default()
            }],
            default_model: Some("primary".into()),
        };
        let reply =
            serde_json::to_value(crate::ServerResult::ChatModelCatalog(catalog.clone())).unwrap();
        assert_eq!(reply["type"], "chat_model_catalog");
        assert_eq!(reply["data"]["default_model"], "primary");
        assert_eq!(reply["data"]["models"][0]["context_tokens"], 200_000);
        let crate::ServerResult::ChatModelCatalog(decoded) = serde_json::from_value(reply).unwrap()
        else {
            panic!("expected a catalog");
        };
        assert_eq!(decoded, catalog);
    }

    #[test]
    fn model_limits_are_optional_in_both_directions() {
        // A daemon from before the limits sends models without them.
        let older: ChatModel = serde_json::from_value(serde_json::json!({
            "id": "local-qwen4",
            "name": "Qwen4",
            "provider": "oMLX",
            "thinking_levels": ["off", "high"],
        }))
        .unwrap();
        assert_eq!(
            older,
            ChatModel {
                id: "local-qwen4".into(),
                name: "Qwen4".into(),
                provider: "oMLX".into(),
                thinking_levels: vec![ReasoningLevel::Off, ReasoningLevel::High],
                ..ChatModel::default()
            }
        );
        // A client from before them ignores the new keys, as this struct
        // without them shows.
        #[derive(Deserialize)]
        struct BeforeLimits {
            id: String,
            thinking_levels: Vec<ReasoningLevel>,
        }
        let current = ChatModel {
            context_tokens: 262_144,
            output_tokens: 32_768,
            images: true,
            ..older
        };
        let wire = serde_json::to_value(&current).unwrap();
        assert_eq!(wire["context_tokens"], 262_144);
        assert_eq!(wire["output_tokens"], 32_768);
        assert_eq!(wire["images"], true);
        let decoded: BeforeLimits = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(decoded.id, "local-qwen4");
        assert_eq!(decoded.thinking_levels.len(), 2);
        assert_eq!(serde_json::from_value::<ChatModel>(wire).unwrap(), current);
    }

    #[test]
    fn automatic_context_and_batches_have_stable_wire_forms() {
        let change = ChatModelChange::Batch(vec![
            ChatModelChange::Model("local-qwen4".into()),
            ChatModelChange::Context(None),
            ChatModelChange::Context(Some(65_536)),
        ]);
        let wire = serde_json::to_value(&change).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({"type": "batch", "data": [
                {"type": "model", "data": "local-qwen4"},
                {"type": "context", "data": null},
                {"type": "context", "data": 65_536},
            ]})
        );
        assert_eq!(
            serde_json::from_value::<ChatModelChange>(wire).unwrap(),
            change
        );
    }
    #[test]
    fn external_model_fields_are_optional_in_both_directions() {
        // An older daemon sends none of them; a newer one fills them.
        let older: ChatModel = serde_json::from_value(serde_json::json!({
            "id": "local-qwen4",
            "name": "Qwen4",
            "provider": "oMLX",
            "thinking_levels": [],
            "context_tokens": 131_072,
        }))
        .unwrap();
        assert_eq!(older.display_id, None);
        assert_eq!(older.context, None);
        assert_eq!(older.external, None);
        assert_eq!(older.local, None);
        assert_eq!(older.label(), "local-qwen4");
        let local = serde_json::to_value(&older).unwrap();
        for key in ["display_id", "context", "external", "local"] {
            assert!(local.get(key).is_none(), "{key} in {local}");
        }

        let claude = ChatModel {
            id: "claude/claude-opus-5-5".into(),
            name: "Claude Opus 5.5".into(),
            provider: "Claude".into(),
            thinking_levels: Vec::new(),
            context_tokens: 1_000_000,
            output_tokens: 128_000,
            images: true,
            display_id: Some("claude-opus-5-5".into()),
            context: Some(ModelContext {
                choices: vec![200_000, 400_000, 1_000_000],
                default: 400_000,
                reason: "400K is Quip's default for 1M models".into(),
            }),
            external: Some(ExternalModelInfo {
                provider_id: ExternalProviderId::Claude,
                wire_model: "claude-opus-5-5".into(),
                api_window: 1_000_000,
                efforts: vec![EffortOption {
                    id: "high".into(),
                    label: "high".into(),
                    description: String::new(),
                }],
                default_effort: Some("high".into()),
                image_tier: Some(ImageTier::AnthropicHighRes),
                billing: Billing::Unknown,
                endpoint_label: "llm-gateway.example.com".into(),
                via: None,
                untested: false,
            }),
            local: None,
        };
        assert_eq!(claude.label(), "claude-opus-5-5");
        let wire = serde_json::to_value(&claude).unwrap();
        assert_eq!(wire["external"]["provider_id"], "claude");
        assert_eq!(wire["external"]["image_tier"], "anthropic_high_res");
        assert_eq!(wire["external"]["billing"], "unknown");
        assert!(wire["external"].get("untested").is_none());
        assert!(wire["external"]["efforts"][0].get("description").is_none());
        // A client from before these fields reads the row as it always did.
        #[derive(Deserialize)]
        struct BeforeExternal {
            id: String,
            provider: String,
            context_tokens: u64,
            images: bool,
        }
        let decoded: BeforeExternal = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(decoded.id, "claude/claude-opus-5-5");
        assert_eq!(decoded.provider, "Claude");
        assert_eq!(decoded.context_tokens, 1_000_000);
        assert!(decoded.images);
        assert_eq!(serde_json::from_value::<ChatModel>(wire).unwrap(), claude);
    }

    #[test]
    fn request_plans_are_optional_and_distinguish_shared_and_per_request_limits() {
        let old = serde_json::json!({"receipt":"measured","resident":true});
        let info: LocalModelInfo = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(info.request_plan, None);
        assert_eq!(serde_json::to_value(info).unwrap(), old);
        let requests = 4;
        let tokens = 131_072;
        for (kind, plan) in [
            ("shared", RequestPlan::Shared { requests, tokens }),
            ("fixed", RequestPlan::Fixed { requests, tokens }),
            ("copies", RequestPlan::Copies { requests, tokens }),
            ("limit", RequestPlan::Limit { requests }),
        ] {
            let row = LocalModelInfo {
                request_plan: Some(plan),
                ..info
            };
            let wire = serde_json::to_value(row).unwrap();
            let layout = &wire["request_plan"];
            assert_eq!(layout["kind"], kind);
            assert_eq!(layout["requests"], requests);
            assert_eq!(layout.get("tokens").is_some(), kind != "limit");
            assert_eq!(serde_json::from_value::<LocalModelInfo>(wire).unwrap(), row);
        }
    }

    #[test]
    fn managed_child_windows_are_optional_and_auto_can_be_unavailable() {
        let older = serde_json::json!({"receipt": "measured", "resident": true});
        let info: LocalModelInfo = serde_json::from_value(older.clone()).unwrap();
        assert_eq!(info.child_windows, None);
        assert_eq!(serde_json::to_value(info).unwrap(), older);
        for automatic in [Some(65_536), None] {
            let windows = ChildWindows {
                minimum: 32_768,
                automatic,
                maximum: 131_072,
            };
            let row = LocalModelInfo {
                child_windows: Some(windows),
                ..info
            };
            let wire = serde_json::to_value(row).unwrap();
            assert_eq!(wire["child_windows"]["minimum"], 32_768);
            assert_eq!(wire["child_windows"]["maximum"], 131_072);
            assert_eq!(
                wire["child_windows"].get("automatic").is_some(),
                automatic.is_some()
            );
            assert_eq!(serde_json::from_value::<LocalModelInfo>(wire).unwrap(), row);
        }
    }

    #[test]
    fn a_managed_model_says_where_its_ceiling_comes_from_and_whether_it_is_loaded() {
        let model = ChatModel {
            id: "qwen4-standard".into(),
            provider: "oMLX".into(),
            context_tokens: 262_144,
            local: Some(LocalModelInfo {
                receipt: LocalReceipt::Measured,
                resident: true,
                ..LocalModelInfo::default()
            }),
            ..ChatModel::default()
        };
        let wire = serde_json::to_value(&model).unwrap();
        assert_eq!(
            wire["local"],
            serde_json::json!({"receipt": "measured", "resident": true})
        );
        assert_eq!(serde_json::from_value::<ChatModel>(wire).unwrap(), model);
        let shared = LocalModelInfo {
            pool: Some(PoolStatus {
                waiting_for_idle: true,
                max_requests: Some(1),
            }),
            ..LocalModelInfo::default()
        };
        let wire = serde_json::to_value(shared).unwrap();
        assert_eq!(wire["pool"]["waiting_for_idle"], true);
        assert_eq!(wire["pool"]["max_requests"], 1);
        assert_eq!(
            serde_json::from_value::<LocalModelInfo>(wire).unwrap(),
            shared
        );
        let fallback = serde_json::to_value(LocalModelInfo::default()).unwrap();
        assert_eq!(
            fallback,
            serde_json::json!({"receipt": "fallback", "resident": false})
        );
        // A later daemon's source and fields still read.
        let later: LocalModelInfo = serde_json::from_value(serde_json::json!({
            "receipt": "derived",
            "resident": false,
            "shared_with": "qwen4-abliterated",
        }))
        .unwrap();
        assert_eq!(later.receipt, LocalReceipt::Unknown);
        assert_eq!(
            serde_json::from_value::<LocalModelInfo>(serde_json::json!({})).unwrap(),
            LocalModelInfo::default()
        );
        // A client from before the field, whose `ChatModel` had every other
        // field and accepted unknown ones, reads the row as it always did.
        #[derive(Debug, PartialEq, Deserialize)]
        struct BeforeLocal {
            id: String,
            name: String,
            provider: String,
            thinking_levels: Vec<ReasoningLevel>,
            #[serde(default)]
            context_tokens: u64,
            #[serde(default)]
            output_tokens: u32,
            #[serde(default)]
            images: bool,
            #[serde(default)]
            display_id: Option<String>,
            #[serde(default)]
            context: Option<ModelContext>,
            #[serde(default)]
            external: Option<ExternalModelInfo>,
        }
        let wire = serde_json::to_value(&model).unwrap();
        assert!(wire.get("local").is_some());
        assert_eq!(
            serde_json::from_value::<BeforeLocal>(wire).unwrap(),
            BeforeLocal {
                id: "qwen4-standard".into(),
                name: String::new(),
                provider: "oMLX".into(),
                thinking_levels: Vec::new(),
                context_tokens: 262_144,
                output_tokens: 0,
                images: false,
                display_id: None,
                context: None,
                external: None,
            }
        );
        // A row from a later daemon, with a field this one does not know,
        // still reads.
        let mut later = serde_json::to_value(&model).unwrap();
        later["shared_with"] = "qwen4-abliterated".into();
        assert_eq!(serde_json::from_value::<ChatModel>(later).unwrap(), model);
    }

    #[test]
    fn side_agent_preferences_distinguish_off_from_following_the_default() {
        let old = ChatTurnPreferences {
            steering: Default::default(),
            follow_up: Default::default(),
            auto_retry: true,
            default_encourage_side_agents: None,
        };
        let wire = serde_json::to_value(old).unwrap();
        assert!(wire.get("default_encourage_side_agents").is_none());
        assert_eq!(
            serde_json::from_value::<ChatTurnPreferences>(wire).unwrap(),
            old
        );
        let current = ChatTurnPreferences {
            default_encourage_side_agents: Some(false),
            ..old
        };
        assert_eq!(
            serde_json::to_value(current).unwrap()["default_encourage_side_agents"],
            false
        );
        for value in [Some(false), Some(true), None] {
            let preferences = ChatModelPreferences {
                encourage_side_agents: value,
                ..Default::default()
            };
            let wire = serde_json::to_value(&preferences).unwrap();
            assert_eq!(wire.get("encourage_side_agents").is_some(), value.is_some());
            assert_eq!(
                serde_json::from_value::<ChatModelPreferences>(wire).unwrap(),
                preferences
            );
            let change = ChatModelChange::EncourageSideAgents(value);
            let wire = serde_json::to_value(&change).unwrap();
            assert_eq!(
                wire,
                serde_json::json!({"type": "encourage_side_agents", "data": value})
            );
            assert_eq!(
                serde_json::from_value::<ChatModelChange>(wire).unwrap(),
                change
            );
        }
    }

    #[test]
    fn effort_and_per_model_context_preferences_are_omitted_when_unset() {
        let preferences = ChatModelPreferences {
            revision: 2,
            model: Some("claude/claude-opus-5-5".into()),
            effort: Some("max".into()),
            context_by_model: BTreeMap::from([("claude/claude-opus-5-5".into(), 1_000_000)]),
            ..ChatModelPreferences::default()
        };
        let wire = serde_json::to_value(&preferences).unwrap();
        assert_eq!(wire["effort"], "max");
        assert_eq!(
            wire["context_by_model"]["claude/claude-opus-5-5"],
            1_000_000
        );
        assert_eq!(
            serde_json::from_value::<ChatModelPreferences>(wire).unwrap(),
            preferences
        );
        let plain = serde_json::to_value(ChatModelPreferences::default()).unwrap();
        assert!(plain.get("effort").is_none());
        assert!(plain.get("context_by_model").is_none());
        // Records written before these fields load with them empty.
        let older: ChatModelPreferences = serde_json::from_str(
            r#"{"revision":1,"model":null,"thinking":null,"scoped_models":[]}"#,
        )
        .unwrap();
        assert_eq!(older.effort, None);
        assert!(older.context_by_model.is_empty());
        let change = ChatModelChange::Batch(vec![
            ChatModelChange::Model("claude/claude-opus-5-5".into()),
            ChatModelChange::Effort(Some("max".into())),
            ChatModelChange::Effort(None),
        ]);
        let wire = serde_json::to_value(&change).unwrap();
        assert_eq!(
            wire["data"][1],
            serde_json::json!({"type": "effort", "data": "max"})
        );
        assert_eq!(
            wire["data"][2],
            serde_json::json!({"type": "effort", "data": null})
        );
        assert_eq!(
            serde_json::from_value::<ChatModelChange>(wire).unwrap(),
            change
        );
    }

    #[test]
    fn model_context_uses_a_listed_request_or_the_default_and_clamps() {
        let context = ModelContext {
            choices: vec![200_000, 400_000, 1_000_000],
            default: 400_000,
            reason: String::new(),
        };
        assert_eq!(context.effective(None), 400_000);
        assert_eq!(context.effective(Some(1_000_000)), 1_000_000);
        // A request that is no longer a choice uses the default.
        assert_eq!(context.effective(Some(300_000)), 400_000);
        // A default above the choices (the 1M choice was withdrawn) clamps.
        let capped = ModelContext {
            choices: vec![200_000],
            default: 400_000,
            reason: String::new(),
        };
        assert_eq!(capped.effective(Some(1_000_000)), 200_000);
    }

    #[test]
    fn provider_statuses_are_optional_labels_and_tolerate_newer_states() {
        let status = ProviderStatus {
            provider_id: ExternalProviderId::Claude,
            state: ProviderState::Ready,
            code: String::new(),
            guidance: String::new(),
            credentials: vec![CredentialSlot {
                header: "authorization".into(),
                source: "ANTHROPIC_AUTH_TOKEN".into(),
                layer: "user settings env".into(),
            }],
            endpoint: "gateway.example".into(),
            transport: None,
        };
        let wire = serde_json::to_value(&status).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({
                "provider_id": "claude",
                "state": "ready",
                "credentials": [{
                    "header": "authorization",
                    "source": "ANTHROPIC_AUTH_TOKEN",
                    "layer": "user settings env",
                }],
                "endpoint": "gateway.example",
            })
        );
        assert_eq!(
            status.credential_label(),
            "Bearer token (ANTHROPIC_AUTH_TOKEN, user settings env)"
        );
        let newer: ProviderStatus = serde_json::from_value(serde_json::json!({
            "provider_id": "claude", "state": "warming", "extra": true,
        }))
        .unwrap();
        assert_eq!(newer.state, ProviderState::Unknown);
        assert!(newer.credentials.is_empty());
        let key = CredentialSlot {
            header: "x-api-key".into(),
            source: "ANTHROPIC_API_KEY".into(),
            layer: "environment".into(),
        };
        assert_eq!(key.label(), "API key (ANTHROPIC_API_KEY, environment)");
    }

    #[test]
    fn provider_statuses_name_their_auth_type_and_whether_they_are_off() {
        let status = |provider_id, state, code: &str, sources: &[&str]| ProviderStatus {
            provider_id,
            state,
            code: code.into(),
            guidance: String::new(),
            credentials: sources
                .iter()
                .map(|source| CredentialSlot {
                    header: "authorization".into(),
                    source: (*source).into(),
                    layer: "environment".into(),
                })
                .collect(),
            endpoint: String::new(),
            transport: None,
        };
        use ExternalProviderId::{Claude, Codex};
        use ProviderState::{Disabled, Ready, Unavailable};
        let cases = [
            (
                status(Claude, Ready, "", &["ANTHROPIC_AUTH_TOKEN"]),
                Some(ProviderAuth::ApiKey),
            ),
            (
                status(Claude, Ready, "", &["apiKeyHelper"]),
                Some(ProviderAuth::Account),
            ),
            (
                status(Claude, Ready, "", &["ant"]),
                Some(ProviderAuth::Account),
            ),
            (
                status(Codex, Ready, "", &["auth.command"]),
                Some(ProviderAuth::Account),
            ),
            (status(Codex, Ready, "", &[]), None),
            (
                status(Claude, Unavailable, "claude.subscription", &[]),
                Some(ProviderAuth::Subscription),
            ),
            (
                status(Codex, Disabled, "codex.chatgpt", &[]),
                Some(ProviderAuth::Subscription),
            ),
            // What the daemon lists for a ChatGPT login before a Recheck
            // narrows it.
            (
                status(Codex, Unavailable, "codex.needs_codex_login", &[]),
                Some(ProviderAuth::Subscription),
            ),
            (
                status(Codex, Disabled, "codex.not_logged_in", &[]),
                Some(ProviderAuth::Subscription),
            ),
            (
                status(Codex, Unavailable, "codex.api_key_login", &[]),
                Some(ProviderAuth::ApiKey),
            ),
            (
                status(Claude, Unavailable, "claude.keychain_key", &[]),
                Some(ProviderAuth::ApiKey),
            ),
            (
                status(Claude, Unavailable, "claude.ant_failed", &[]),
                Some(ProviderAuth::Account),
            ),
            (status(Claude, Disabled, "claude.disabled", &[]), None),
            (
                status(Claude, Disabled, "claude.no_usable_credential", &[]),
                None,
            ),
            (status(Codex, Disabled, "", &[]), None),
        ];
        for (status, auth) in cases {
            assert_eq!(status.auth(), auth, "{status:?}");
        }
        assert_eq!(ProviderAuth::ApiKey.label(), "API key");
        assert_eq!(ProviderAuth::Account.label(), "account");
        assert_eq!(ProviderAuth::Subscription.label(), "subscription");

        assert!(status(Claude, Disabled, "claude.disabled", &[]).off_in_settings());
        assert!(status(Codex, Disabled, "codex.disabled", &[]).off_in_settings());
        assert!(!status(Codex, Disabled, "claude.disabled", &[]).off_in_settings());
        assert!(!status(Claude, Disabled, "claude.no_home", &[]).off_in_settings());
        // An older daemon leaves a disabled provider's code empty.
        assert!(!status(Claude, Disabled, "", &[]).off_in_settings());
    }

    #[test]
    fn provider_check_reports_have_a_stable_wire_form() {
        let report = ProviderCheckReport {
            session_id: SessionId::new(),
            provider: ExternalProviderId::Codex,
            provenance: vec![ProviderField {
                name: "endpoint".into(),
                value: "https://api.openai.com/v1  (built-in openai)".into(),
            }],
            checks: vec![ProviderCheckLine {
                name: "providers.codex.reachable".into(),
                level: CheckLevel::Ok,
                detail: "GET /models 200".into(),
            }],
            checked_at: 7,
        };
        let wire = serde_json::to_value(&report).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({
                "session_id": report.session_id,
                "provider": "codex",
                "provenance": [{
                    "name": "endpoint",
                    "value": "https://api.openai.com/v1  (built-in openai)",
                }],
                "checks": [{
                    "name": "providers.codex.reachable",
                    "level": "ok",
                    "detail": "GET /models 200",
                }],
                "checked_at": 7,
            })
        );
        assert_eq!(
            serde_json::from_value::<ProviderCheckReport>(wire).unwrap(),
            report
        );
        let newer: ProviderCheckReport = serde_json::from_value(serde_json::json!({
            "session_id": report.session_id,
            "provider": "claude",
            "checks": [{"name": "providers.claude.x", "level": "skipped", "detail": ""}],
            "checked_at": 1,
            "extra": true,
        }))
        .unwrap();
        assert!(newer.provenance.is_empty());
        assert_eq!(newer.checks[0].level, CheckLevel::Unknown);

        let request = serde_json::to_value(crate::ClientAction::CheckProvider {
            session_id: report.session_id,
            provider: ExternalProviderId::Claude,
        })
        .unwrap();
        assert_eq!(
            request,
            serde_json::json!({
                "type": "check_provider",
                "data": {"session_id": report.session_id, "provider": "claude"},
            })
        );
        let reply =
            serde_json::to_value(crate::ServerResult::ProviderCheck(Box::new(report.clone())))
                .unwrap();
        assert_eq!(reply["type"], "provider_check");
        let crate::ServerResult::ProviderCheck(decoded) = serde_json::from_value(reply).unwrap()
        else {
            panic!("expected a provider check");
        };
        assert_eq!(*decoded, report);
    }

    #[test]
    fn a_provider_unavailable_reason_parses_into_its_code_and_guidance() {
        assert_eq!(
            ProviderUnavailable::parse(
                "provider_unavailable: claude.disabled. Claude models are off; choose another."
            ),
            Some(ProviderUnavailable {
                code: "claude.disabled",
                guidance: "Claude models are off; choose another.",
            })
        );
        assert_eq!(
            ProviderUnavailable::parse("provider_unavailable: claude.no_home."),
            Some(ProviderUnavailable {
                code: "claude.no_home",
                guidance: "",
            })
        );
        for other in [
            "the 40000-token context ceiling cannot hold a Claude request",
            "provider_unavailable: Not A Code. text",
            "provider_unavailable: ",
        ] {
            assert_eq!(ProviderUnavailable::parse(other), None, "{other}");
        }
    }
}
