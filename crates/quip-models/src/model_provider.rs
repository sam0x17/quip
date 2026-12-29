//! The transport one model request uses.

use crate::{
    AssistantResponse, CompletionRequest, CompletionStream, OpenAiProvider, Result, TokenCount,
    catalog::ReasoningLevel,
    vision::ImageTokenProfile,
    wire::{
        anthropic::AnthropicProvider,
        claude_session::ClaudeSessionProvider,
        codex_pipe::CodexPipeProvider,
        responses::{ResponsesProvider, request::COMPACT_AT_ITEMS},
    },
};

/// The provider behind a route. Each variant drives one wire protocol, so a
/// local request takes the same Chat Completions path, with the same bytes,
/// as it did before hosted providers existed. Hosted APIs and the CLI
/// transports are added as variants.
#[derive(Clone, Debug)]
pub enum ModelProvider {
    /// A local engine, or another endpoint that speaks OpenAI Chat
    /// Completions.
    OpenAiChat(OpenAiProvider),
    /// Claude over the Anthropic Messages API.
    Anthropic(AnthropicProvider),
    /// A model over the OpenAI Responses API, such as a Codex provider's.
    Responses(ResponsesProvider),
    /// A Codex model through the user's own Codex app-server daemon, one
    /// ephemeral thread per step (the codex-pipe transport, CP).
    CodexPipe(CodexPipeProvider),
    /// Claude through Claude Code, one throwaway `claude -p` per step,
    /// with the user's own login (the claude-session transport, CT).
    ClaudeSession(ClaudeSessionProvider),
}

impl From<OpenAiProvider> for ModelProvider {
    fn from(provider: OpenAiProvider) -> Self {
        Self::OpenAiChat(provider)
    }
}

impl From<AnthropicProvider> for ModelProvider {
    fn from(provider: AnthropicProvider) -> Self {
        Self::Anthropic(provider)
    }
}

impl From<ResponsesProvider> for ModelProvider {
    fn from(provider: ResponsesProvider) -> Self {
        Self::Responses(provider)
    }
}

impl From<CodexPipeProvider> for ModelProvider {
    fn from(provider: CodexPipeProvider) -> Self {
        Self::CodexPipe(provider)
    }
}

impl From<ClaudeSessionProvider> for ModelProvider {
    fn from(provider: ClaudeSessionProvider) -> Self {
        Self::ClaudeSession(provider)
    }
}

impl ModelProvider {
    /// Whether every transport this request can take supplies original
    /// argument JSON. Re-encoding an already parsed object loses duplicate
    /// fields. A pipe can lose raw events during thread startup and a CLI
    /// session can switch to whole assistant frames during generation.
    pub fn preserves_tool_argument_json(&self) -> bool {
        match self {
            Self::OpenAiChat(_) | Self::Responses(_) => true,
            // A refused gateway request can be forwarded to a CLI session
            // without returning to the executor for a new tool selection.
            Self::Anthropic(provider) => !provider.has_fallback(),
            Self::CodexPipe(_) | Self::ClaudeSession(_) => false,
        }
    }

    /// The model id messages from this provider carry: the wire id for a
    /// local backend, and the route's internal id, such as
    /// `claude/claude-opus-5-5`, for a hosted model when it has one.
    pub fn model(&self) -> &str {
        match self {
            Self::OpenAiChat(provider) => &provider.profile().model,
            Self::Anthropic(provider) => provider
                .settings()
                .id
                .as_deref()
                .unwrap_or(provider.model()),
            Self::Responses(provider) => provider
                .settings()
                .id
                .as_deref()
                .unwrap_or(provider.model()),
            Self::CodexPipe(provider) => provider
                .settings()
                .id
                .as_deref()
                .unwrap_or(provider.model()),
            Self::ClaudeSession(provider) => provider
                .settings()
                .id
                .as_deref()
                .unwrap_or(provider.model()),
        }
    }

    /// Whether this route accepts image input. A text-only route can still
    /// produce previews for the user through tools.
    pub fn supports_images(&self) -> bool {
        match self {
            Self::OpenAiChat(provider) => provider.profile().supports_images,
            Self::Anthropic(provider) => provider.settings().traits.images,
            Self::Responses(provider) => provider.settings().images,
            Self::CodexPipe(provider) => provider.settings().images,
            Self::ClaudeSession(provider) => provider.settings().traits.images,
        }
    }

    /// How the provider's model turns an image into prompt tokens.
    pub fn image_tokens(&self) -> ImageTokenProfile {
        match self {
            Self::OpenAiChat(provider) => provider.profile().image_tokens,
            Self::Anthropic(provider) => provider.image_tokens(),
            Self::Responses(provider) => provider.image_tokens(),
            Self::CodexPipe(provider) => provider.image_tokens(),
            Self::ClaudeSession(provider) => provider.image_tokens(),
        }
    }

    /// Chat-template control-token spellings the backend turns into real
    /// tokens in text, which the injection defenses neutralise. `None` for
    /// the hosted APIs, which separate roles structurally, including the
    /// Codex pipe and claude-session steps that reach them.
    pub fn control_tokens(&self) -> Option<&'static [&'static str]> {
        match self {
            Self::OpenAiChat(provider) => provider.profile().control_tokens,
            Self::Anthropic(_)
            | Self::Responses(_)
            | Self::CodexPipe(_)
            | Self::ClaudeSession(_) => None,
        }
    }

    /// Whether the executor asks [`Self::count_tokens`] for an exact count
    /// before every request. Never for Claude: its `count_tokens` is a round
    /// trip that the external estimator makes only without a usage anchor
    /// (EP §5.5, A23), through [`AnthropicProvider::counts_tokens`]. Never
    /// for the Responses API, which has no counting call in v1, nor for the
    /// Codex pipe, which reaches the same API, nor for a claude-session step,
    /// whose login Quip never holds (CT §9).
    pub fn supports_token_counting(&self) -> bool {
        match self {
            Self::OpenAiChat(provider) => provider.supports_token_counting(),
            Self::Anthropic(_)
            | Self::Responses(_)
            | Self::CodexPipe(_)
            | Self::ClaudeSession(_) => false,
        }
    }

    /// Whether the executor may ask [`Self::count_tokens`] for a request its
    /// estimator could not anchor on usage: a Claude endpoint that counts
    /// ([`AnthropicProvider::counts_tokens`]). Local backends count every
    /// request or none, by [`Self::supports_token_counting`].
    pub fn counts_unanchored(&self) -> bool {
        match self {
            Self::OpenAiChat(_)
            | Self::Responses(_)
            | Self::CodexPipe(_)
            | Self::ClaudeSession(_) => false,
            Self::Anthropic(provider) => provider.counts_tokens(),
        }
    }

    /// Count the request's input tokens with the backend's own tokenizer.
    pub async fn count_tokens(&self, request: &CompletionRequest) -> Result<TokenCount> {
        match self {
            Self::OpenAiChat(provider) => provider.count_tokens(request).await,
            Self::Anthropic(provider) => provider.count_tokens(request).await,
            Self::Responses(provider) => Err(crate::ModelError::new(
                crate::ErrorKind::Unsupported,
                format!("{} has no token counting call", provider.model()),
            )),
            Self::CodexPipe(provider) => Err(crate::ModelError::new(
                crate::ErrorKind::Unsupported,
                format!("{} has no token counting call", provider.model()),
            )),
            Self::ClaudeSession(provider) => Err(crate::ModelError::new(
                crate::ErrorKind::Unsupported,
                format!("{} has no token counting call", provider.model()),
            )),
        }
    }

    /// Dropping this future or the returned stream cancels its network work.
    pub async fn stream(&self, request: CompletionRequest) -> Result<CompletionStream> {
        match self {
            Self::OpenAiChat(provider) => provider.stream(request).await,
            Self::Anthropic(provider) if provider.has_fallback() => {
                use crate::wire::anthropic::Opened;
                match provider.open_messages(&request, true).await? {
                    Opened::Stream(stream) => Ok(stream.into()),
                    // Nothing of the request was streamed. When the other
                    // route can't start, or fails before it streams
                    // anything, the request fails as the endpoint answered
                    // it, for the executor's retries to treat as before.
                    // The other route's own permit bounds how many refused
                    // requests run there at once; a cancelled request drops
                    // this future, and its wait with it.
                    Opened::Refused { error, route } => {
                        let held = match route.permit {
                            Some(permit) => match permit.acquire_owned().await {
                                Ok(held) => Some(held),
                                Err(_) => return Err(error),
                            },
                            None => None,
                        };
                        match Box::pin(route.provider.stream(request)).await {
                            Ok(stream) => {
                                Ok(stream.on_answer(route.answered).instead_of(error, held))
                            }
                            Err(_) => Err(error),
                        }
                    }
                }
            }
            Self::Anthropic(provider) => provider.stream(request).await.map(CompletionStream::from),
            Self::Responses(provider) => provider.stream(request).await.map(CompletionStream::from),
            Self::CodexPipe(provider) => provider.stream(request).await.map(CompletionStream::from),
            Self::ClaudeSession(provider) => {
                provider.stream(request).await.map(CompletionStream::from)
            }
        }
    }

    pub async fn complete(&self, request: CompletionRequest) -> Result<AssistantResponse> {
        match self {
            Self::OpenAiChat(provider) => provider.complete(request).await,
            Self::Anthropic(_)
            | Self::Responses(_)
            | Self::CodexPipe(_)
            | Self::ClaudeSession(_) => {
                let mut stream = self.stream(request).await?;
                while stream.next_event().await?.is_some() {}
                stream.into_result()
            }
        }
    }

    /// Use the lowest supported reasoning level for a summary.
    pub fn summary_reasoning(&self) -> Option<ReasoningLevel> {
        match self {
            Self::OpenAiChat(provider) => provider.profile().minimum_reasoning(),
            // Effort is the provider's setting, not a reasoning level.
            Self::Anthropic(_)
            | Self::Responses(_)
            | Self::CodexPipe(_)
            | Self::ClaudeSession(_) => None,
        }
    }

    /// The output limit a request sends, given the policy's output reserve
    /// and the request's estimated input tokens, or `None` to send none.
    /// Chat Completions always sends the reserve, so local requests keep
    /// their bytes; Claude sizes `max_tokens` from the input (EP §5.7). A
    /// Responses request sends none, as Codex sends none (EP §5.3.1), and
    /// the Codex pipe can't send one. A claude-session step sizes it as
    /// Claude does and passes it as `CLAUDE_CODE_MAX_OUTPUT_TOKENS` (CT §9).
    pub fn request_output_tokens(&self, output_reserve: u64, input_tokens: u64) -> Option<u64> {
        match self {
            Self::OpenAiChat(_) => Some(output_reserve),
            Self::Anthropic(provider) => Some(provider.request_max_tokens(input_tokens)),
            Self::ClaudeSession(provider) => Some(provider.request_max_tokens(input_tokens)),
            Self::Responses(_) | Self::CodexPipe(_) => None,
        }
    }

    /// Whether `request` reaches the provider's item trigger, which
    /// compacts a chat before its input items reach the API's cap (EP
    /// §7.4): [`COMPACT_AT_ITEMS`] for a Responses request, and for a pipe
    /// step, whose items Codex sends to the same API. Other wire protocols
    /// have no item cap.
    pub fn reaches_item_trigger(&self, request: &CompletionRequest) -> bool {
        match self {
            Self::Responses(provider) => provider.count_items(request) >= COMPACT_AT_ITEMS,
            Self::CodexPipe(provider) => provider.count_items(request) >= COMPACT_AT_ITEMS,
            Self::OpenAiChat(_) | Self::Anthropic(_) | Self::ClaudeSession(_) => false,
        }
    }

    /// The provider for a summary or a compaction, whose events reach no
    /// one: a Codex pipe step that leaves the pipe's queued notices (an
    /// untested Codex version, the degrade path, a disabled MCP server), or
    /// a claude-session step that leaves its gate's (an untested Claude Code
    /// version, drift), queued for the next turn step to report (CP §3.4,
    /// CT §12.4). Other providers report no notices of their own and are
    /// unchanged.
    pub fn without_notices(&self) -> Self {
        match self {
            Self::CodexPipe(provider) if provider.settings().report_notices => {
                let mut settings = provider.settings().clone();
                settings.report_notices = false;
                Self::CodexPipe(provider.with_settings(settings))
            }
            Self::ClaudeSession(provider) if provider.settings().report_notices => {
                let mut settings = provider.settings().clone();
                settings.report_notices = false;
                Self::ClaudeSession(provider.with_settings(settings))
            }
            Self::Anthropic(provider) if provider.has_fallback() => {
                Self::Anthropic(provider.without_fallback_notices())
            }
            other => other.clone(),
        }
    }

    /// The provider for a private chat: nothing the request carries is
    /// stored for later reuse where the backend would keep it durably, as
    /// oMLX's cache store does. A private Claude request is identical to any
    /// other (EP §7.1): its prompt cache lives minutes in the API and is not
    /// durable content, and dropping its breakpoints would bill every turn's
    /// whole prefix at the full input rate. A Responses request always
    /// sends `store: false`, so a private one is identical too, and a pipe
    /// step runs on an ephemeral thread that Codex never writes down. A
    /// claude-session step's session file lives in its step directory,
    /// removed when the step ends (CT §14.1).
    pub fn without_cache_store(self) -> Self {
        match self {
            Self::OpenAiChat(provider) => Self::OpenAiChat(provider.without_cache_store()),
            hosted @ (Self::Anthropic(_)
            | Self::Responses(_)
            | Self::CodexPipe(_)
            | Self::ClaudeSession(_)) => hosted,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EndpointConfig, ProviderProfile, StreamLimits};

    fn provider(profile: ProviderProfile) -> ModelProvider {
        OpenAiProvider::new(
            EndpointConfig::new("http://127.0.0.1:1/v1/chat/completions").unwrap(),
            profile,
            StreamLimits::default(),
        )
        .unwrap()
        .into()
    }

    #[test]
    fn chat_completions_keep_their_profile_and_reserve() {
        let qwen = provider(ProviderProfile::qwen_omlx("local-qwen4"));
        assert!(qwen.preserves_tool_argument_json());
        assert!(qwen.supports_images());
        assert_eq!(qwen.model(), "local-qwen4");
        assert_eq!(qwen.image_tokens(), ImageTokenProfile::Qwen4Omlx);
        assert!(!qwen.supports_token_counting());
        assert_eq!(qwen.summary_reasoning(), Some(ReasoningLevel::Off));
        for input in [0, 1, 900_000] {
            assert_eq!(qwen.request_output_tokens(32_768, input), Some(32_768));
        }
        let generic = provider(ProviderProfile::generic("generic", 4_096));
        assert_eq!(generic.summary_reasoning(), None);
        let private = generic.without_cache_store();
        assert_eq!(private.model(), "generic");
        assert!(format!("{private:?}").contains("OpenAiProvider"));
    }

    #[test]
    fn internal_summaries_use_the_lowest_valid_effort_for_each_template() {
        for model in crate::catalog::MODEL_CATALOG {
            let expected = model.mac_profile.capabilities.reasoning_levels[0];
            for profile in [
                ProviderProfile::managed_omlx(model.mac_profile.model_alias),
                ProviderProfile::managed_llama_cpp(model.id),
            ] {
                assert_eq!(
                    provider(profile).summary_reasoning(),
                    Some(expected),
                    "{}",
                    model.id
                );
            }
        }
    }

    #[test]
    fn cli_transports_cannot_promise_original_arguments_before_a_step() {
        use crate::{
            external::http::EndpointKey,
            wire::{
                anthropic::model::ModelTraits,
                claude_session::{ClaudeSessionHost, ClaudeSessionSettings},
                codex_pipe::{CodexPipe, CodexPipeSettings, PureCatalog},
            },
        };
        use quip_external_config::claude::models::{ModelSource, ResolvedClaudeModel};
        use std::sync::Arc;

        let root = tempfile::tempdir().unwrap();
        let path = root.path();
        let catalog = PureCatalog::build(br#"{"models":[{"slug":"m"}]}"#, &["m"])
            .unwrap()
            .write(&path.join("catalog"))
            .unwrap();
        let pipe = CodexPipe::new(path.join("home"), path.join("state"), "0.1.0-test");
        let mut pipe_settings = CodexPipeSettings::new("m", "gw", catalog);
        pipe_settings.images = false;
        let codex = ModelProvider::from(CodexPipeProvider::new(Arc::new(pipe), pipe_settings));
        assert!(!codex.supports_images());
        let (host, _) =
            ClaudeSessionHost::open_with_scratch(path.join("session"), path.join("scratch"))
                .unwrap();
        let model = ResolvedClaudeModel {
            id: "claude-opus-5-5".into(),
            alias_of: None,
            one_m: false,
            source: ModelSource::Requested,
        };
        let settings = ClaudeSessionSettings::new(
            model.id.clone(),
            ModelTraits::from_table(&model),
            path.join("unused-cli"),
            EndpointKey::claude_session(&path.join("config"), "isolated", None),
            Arc::default(),
        );
        let claude = ModelProvider::from(ClaudeSessionProvider::new(host, settings));
        assert!(claude.supports_images());
        for route in [codex, claude] {
            assert!(!route.preserves_tool_argument_json());
        }
    }
}
