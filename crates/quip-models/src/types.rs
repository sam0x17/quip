use crate::vision::ImageTokenProfile;
pub use quip_types::{ItemTag, TransientCause};
use quip_types::{ReasoningLevel, ReasoningSeal, TimestampMs, TokenUsage};
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    Unsupported,
    ContextOverflow,
    /// The shared llama.cpp pool ran out of free cells across slots.
    PoolExhausted,
    /// An overlapping generation put the shared memory domain under pressure.
    PoolPressure,
    MemoryAdmission,
    Transport,
    InvalidRequest,
    Authentication,
    RateLimited,
    Cancelled,
    Truncated,
    UncertainResponse,
    Protocol,
    /// A completed tool response supplied invalid JSON or a non-object
    /// argument. No call in the response was accepted. A caller may ask
    /// for a corrected reply without retrying a transport failure.
    MalformedToolArguments,
    LimitExceeded,
    Backend,
    /// The account's quota, spend limit or plan usage is used up. Never retried
    /// automatically; `resets_at` says when a plan limit ends, if known.
    QuotaExhausted,
    /// The provider or Quip declined the request on policy grounds, such as a
    /// destination guard that refused to send a credential. Never retried.
    Refused,
}

/// Transport and backend diagnostics are sanitized before entering this type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelError {
    pub kind: ErrorKind,
    pub message: String,
    /// The HTTP status of an error response, when one was received.
    pub status: Option<u16>,
    /// Set where the failure is observed. `None` is never retried automatically.
    pub transient: Option<TransientCause>,
    /// The server's requested minimum delay from a delta-seconds `Retry-After`,
    /// at most ten minutes.
    pub retry_after_ms: Option<u64>,
    /// The numbers a backend's memory guard sent with a
    /// [`ErrorKind::MemoryAdmission`] refusal, when it sent any. Boxed, as
    /// only a local engine's refusal carries them, to keep every error small.
    pub memory: Option<Box<MemoryRejection>>,
    /// When a [`ErrorKind::QuotaExhausted`] plan limit ends, in Unix
    /// milliseconds, if the provider said.
    pub resets_at: Option<TimestampMs>,
    /// The provider's error type or code, scrubbed and at most 64 characters,
    /// shown in parentheses after the message.
    pub provider_code: Option<String>,
}

impl ModelError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            status: None,
            transient: None,
            retry_after_ms: None,
            memory: None,
            resets_at: None,
            provider_code: None,
        }
    }

    /// A failure that repeating the same request may resolve.
    pub fn transient(kind: ErrorKind, message: impl Into<String>, cause: TransientCause) -> Self {
        Self {
            transient: Some(cause),
            ..Self::new(kind, message)
        }
    }

    pub fn is_transient(&self) -> bool {
        self.transient.is_some()
    }

    /// Whether a credential command (`apiKeyHelper`, the `ant` token or a
    /// Codex `[auth]` command) failed, so nothing was sent. Another request
    /// of the same turn would run it again and fail the same way (EP
    /// §4.2.5).
    pub fn is_credential_command_failure(&self) -> bool {
        self.kind == ErrorKind::Authentication
            && self
                .provider_code
                .as_deref()
                .is_some_and(|code| quip_external_config::command::FAILURE_CODES.contains(&code))
    }
}

/// The byte counts oMLX's prefill memory guard reports beside its message
/// when it refuses a prompt (`prefill_memory_exceeded`) or stops one during
/// prefill (`prefill_memory_aborted`). Clients read these instead of the
/// rounded figures in the message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryRejection {
    /// The guard stopped a prompt it had admitted, during prefill.
    pub aborted: bool,
    /// The peak memory the guard predicted for the request.
    pub estimated_bytes: Option<u64>,
    /// The guard's limit at the time.
    pub limit_bytes: Option<u64>,
}

impl fmt::Display for ModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl std::error::Error for ModelError {}

pub type Result<T> = std::result::Result<T, ModelError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderProtocol {
    OpenAi,
    LlamaCpp,
}

/// Native effort controls for families whose templates require a level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EffortTemplate {
    Muse,
    Nano,
}

/// Capabilities must describe the configured backend, not just model metadata.
#[derive(Clone, Debug)]
pub struct ProviderProfile {
    pub model: String,
    pub protocol: ProviderProtocol,
    pub max_output_tokens: u32,
    pub supports_images: bool,
    pub supports_tools: bool,
    pub qwen_reasoning: bool,
    /// Cascade's text-only template accepts a boolean thinking switch.
    pub cascade: bool,
    pub effort_template: Option<EffortTemplate>,
    /// The managed oMLX server can end thinking early to leave room for
    /// tools and text. External Qwen endpoints share the base profile.
    pub omlx_thinking_budget: bool,
    pub stream_usage: bool,
    pub require_done: bool,
    /// Vision preprocessing used to charge image prompt tokens before dispatch.
    pub image_tokens: ImageTokenProfile,
    /// Chat-template control-token spellings this backend turns into real
    /// tokens when they appear in text. Quip's injection defenses neutralise
    /// them in every request string. `None` for APIs that separate roles
    /// structurally.
    pub control_tokens: Option<&'static [&'static str]>,
}

impl ProviderProfile {
    pub fn supports_reasoning(&self) -> bool {
        self.qwen_reasoning || self.cascade || self.effort_template.is_some()
    }

    /// Lowest valid setting for internal requests and output recovery.
    /// Some managed templates require reasoning even for a short answer.
    pub fn minimum_reasoning(&self) -> Option<ReasoningLevel> {
        if self.effort_template.is_some() {
            Some(ReasoningLevel::Low)
        } else {
            self.supports_reasoning().then_some(ReasoningLevel::Off)
        }
    }

    pub fn cascade_omlx(model: impl Into<String>) -> Self {
        Self {
            cascade: true,
            supports_tools: true,
            stream_usage: true,
            control_tokens: Some(crate::control_tokens::CASCADE_CONTROL_TOKENS),
            ..Self::generic(model, crate::catalog::MAC_CASCADE_PROFILE.max_output_tokens)
        }
    }

    /// Match a catalog ID or the exact managed alias, with an optional
    /// numeric replica suffix. External endpoints never enter this path.
    pub fn managed_omlx(model: impl Into<String>) -> Self {
        use crate::{
            catalog::{CASCADE_FAMILY, MODEL_CATALOG, MUSE_FAMILY, NANO_FAMILY},
            control_tokens::{MUSE_CONTROL_TOKENS, NANO_CONTROL_TOKENS},
        };
        let model = model.into();
        let entry = MODEL_CATALOG.iter().find(|entry| {
            let alias = entry.mac_profile.model_alias;
            model == entry.id
                || model == alias
                || model
                    .strip_prefix(alias)
                    .and_then(|s| s.strip_prefix('-'))
                    .is_some_and(|s| {
                        s.bytes().all(|c| c.is_ascii_digit()) && s.parse::<u32>().is_ok()
                    })
        });
        let Some(entry) = entry else {
            return Self::qwen_omlx(model);
        };
        let (template, image_tokens, tokens) = match entry.family {
            CASCADE_FAMILY => return Self::cascade_omlx(model),
            MUSE_FAMILY => (
                EffortTemplate::Muse,
                ImageTokenProfile::MuseGlimmer,
                MUSE_CONTROL_TOKENS,
            ),
            NANO_FAMILY => (
                EffortTemplate::Nano,
                ImageTokenProfile::MistralNano,
                NANO_CONTROL_TOKENS,
            ),
            _ => return Self::qwen_omlx(model),
        };
        Self {
            effort_template: Some(template),
            supports_images: true,
            supports_tools: true,
            stream_usage: true,
            image_tokens,
            control_tokens: Some(tokens),
            ..Self::generic(model, entry.mac_profile.max_output_tokens)
        }
    }

    pub fn managed_llama_cpp(model: impl Into<String>) -> Self {
        let mut profile = Self::managed_omlx(model);
        profile.protocol = ProviderProtocol::LlamaCpp;
        if profile.qwen_reasoning {
            profile.image_tokens = ImageTokenProfile::Qwen4LlamaCpp;
        }
        profile
    }

    pub fn qwen_omlx(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            protocol: ProviderProtocol::OpenAi,
            max_output_tokens: 32_768,
            supports_images: true,
            supports_tools: true,
            qwen_reasoning: true,
            cascade: false,
            effort_template: None,
            omlx_thinking_budget: false,
            stream_usage: true,
            require_done: true,
            image_tokens: ImageTokenProfile::Qwen4Omlx,
            control_tokens: Some(crate::control_tokens::QWEN_CONTROL_TOKENS),
        }
    }

    /// The pinned llama.cpp server with the Qwen4 Jinja template and projector.
    /// llama.cpp tokenizes the rendered prompt as a single string, so literal
    /// special-token spellings in message text can become control tokens.
    /// Reported counts describe that backend's generation input.
    pub fn qwen_llama_cpp(model: impl Into<String>) -> Self {
        Self {
            protocol: ProviderProtocol::LlamaCpp,
            image_tokens: ImageTokenProfile::Qwen4LlamaCpp,
            ..Self::qwen_omlx(model)
        }
    }

    /// Generic endpoints opt in explicitly to optional extensions.
    pub fn generic(model: impl Into<String>, max_output_tokens: u32) -> Self {
        Self {
            model: model.into(),
            protocol: ProviderProtocol::OpenAi,
            max_output_tokens,
            supports_images: false,
            supports_tools: false,
            qwen_reasoning: false,
            cascade: false,
            effort_template: None,
            omlx_thinking_budget: false,
            stream_usage: false,
            require_done: true,
            image_tokens: ImageTokenProfile::Qwen4Conservative,
            control_tokens: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct StreamLimits {
    pub request_bytes: usize,
    pub image_bytes: usize,
    pub images: usize,
    pub tool_calls: usize,
    pub tool_argument_bytes: usize,
    pub output_text_bytes: usize,
    pub thinking_bytes: usize,
    pub aggregate_bytes: usize,
    pub sse_line_bytes: usize,
    pub sse_event_bytes: usize,
    pub max_events: usize,
    /// Tokenize endpoints return token IDs even when only a count is needed.
    pub token_count_response_bytes: usize,
}

impl Default for StreamLimits {
    fn default() -> Self {
        Self {
            request_bytes: 64 * 1024 * 1024,
            image_bytes: 16 * 1024 * 1024,
            images: 16,
            tool_calls: 128,
            tool_argument_bytes: 1024 * 1024,
            output_text_bytes: 8 * 1024 * 1024,
            thinking_bytes: 8 * 1024 * 1024,
            aggregate_bytes: 64 * 1024 * 1024,
            sse_line_bytes: 2 * 1024 * 1024,
            sse_event_bytes: 2 * 1024 * 1024,
            max_events: 100_000,
            token_count_response_bytes: 16 * 1024 * 1024,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

pub(crate) fn valid_tool_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

pub(crate) fn valid_tool_call_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && !value
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FinishReason {
    Stop,
    ToolCalls,
    Length,
    ContentFilter,
    Other(String),
}

/// One block of an assistant message, in the order the model produced it.
#[derive(Clone, Debug, PartialEq)]
pub enum AssistantPart {
    /// Readable reasoning, with the seal its provider returned, if any.
    Thinking {
        text: String,
        seal: Option<Box<ReasoningSeal>>,
    },
    /// Text, with what its Responses output item carried besides it.
    Text {
        text: String,
        item: Option<Box<ItemTag>>,
    },
    /// A tool call, with what its Responses output item carried besides it.
    ToolCall {
        call: ToolCall,
        item: Option<Box<ItemTag>>,
    },
}

impl AssistantPart {
    pub fn thinking(text: impl Into<String>) -> Self {
        Self::Thinking {
            text: text.into(),
            seal: None,
        }
    }

    /// Text without an item tag.
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            item: None,
        }
    }

    /// A tool call without an item tag.
    pub fn tool_call(call: ToolCall) -> Self {
        Self::ToolCall { call, item: None }
    }
}

/// The kind of content block a [`ModelEvent::Boundary`] starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockKind {
    Text,
    Thinking,
    ToolCall,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ModelEvent {
    Text(String),
    Thinking(String),
    ToolCallFragment {
        index: u32,
        id: Option<String>,
        name: Option<String>,
        arguments: String,
    },
    Usage(TokenUsage),
    /// A provider finish signal; executable output still requires stream validation.
    Finish(FinishReason),
    /// A new content block starts. Only a provider whose wire format has
    /// separate blocks sends it; Chat Completions streams never do.
    Boundary(BlockKind),
    /// Seals the thinking block that started last. The payload is opaque and
    /// is never shown.
    Seal(Box<ReasoningSeal>),
    /// A one-time notice for the user from the transport, such as an
    /// untested Codex version (CP §12.3). Never model output, never sent
    /// back to the model.
    Notice(String),
}

/// Visible partial output cannot be dispatched as executable assistant tools.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PartialResponse {
    pub text: String,
    pub thinking: String,
    pub tool_calls: Vec<PartialToolCall>,
    pub usage: TokenUsage,
    pub finish_reason: Option<FinishReason>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PartialToolCall {
    pub index: u32,
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AssistantResponse {
    pub text: String,
    pub thinking: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: TokenUsage,
    pub finish_reason: FinishReason,
    /// The response's blocks in stream order, with any seals, from a provider
    /// whose wire format has separate blocks. They hold the same text, thinking
    /// and tool calls as the fields above, which stay filled: `text` is the
    /// text parts concatenated and `thinking` the thinking parts, sealed or
    /// not, concatenated, as their stream events were. Empty for Chat
    /// Completions, whose message is its thinking, its text and then its tool
    /// calls.
    pub parts: Vec<AssistantPart>,
    /// Set when the provider declined to continue and ended the turn
    /// normally (Anthropic's `stop_reason: refusal`, finish
    /// `ContentFilter`): the notice to show, such as "Claude declined to
    /// continue (cyber)". A terminal turn, not an error (EP §9.1), whose
    /// `tool_calls` and parts hold no tool call. Chat Completions never
    /// sets it.
    pub refusal: Option<String>,
}

/// Accuracy of the configured matching tokenizer endpoint's prompt contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenCountExactness {
    /// Uses the backend's generation template for text and tool messages. This
    /// is not an independent hardware-capacity or backend-version measurement.
    BackendTextAndTools,
    /// The backend counted text and tools with every image part removed, and
    /// each image added the profile's vision-token estimate for its header
    /// dimensions. The image share has not been confirmed by a backend.
    BackendTextAndToolsWithEstimatedImages,
    /// A hosted provider's own counting endpoint counted the whole request,
    /// images included, such as Anthropic's `count_tokens`.
    ProviderCounted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TokenCount {
    pub input_tokens: u64,
    /// Configured backend limit, which may exceed hardware admission capacity.
    pub backend_max_model_len: Option<u64>,
    pub exactness: TokenCountExactness,
}
