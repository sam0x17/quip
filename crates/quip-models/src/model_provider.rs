//! The transport one model request uses.

use crate::{
    AssistantResponse, CompletionRequest, CompletionStream, OpenAiProvider, Result, TokenCount,
    catalog::ReasoningLevel, vision::ImageTokenProfile,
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
}

impl From<OpenAiProvider> for ModelProvider {
    fn from(provider: OpenAiProvider) -> Self {
        Self::OpenAiChat(provider)
    }
}

impl ModelProvider {
    /// The model id the provider sends on the wire.
    pub fn model(&self) -> &str {
        match self {
            Self::OpenAiChat(provider) => &provider.profile().model,
        }
    }

    /// How the provider's model turns an image into prompt tokens.
    pub fn image_tokens(&self) -> ImageTokenProfile {
        match self {
            Self::OpenAiChat(provider) => provider.profile().image_tokens,
        }
    }

    /// Whether [`Self::count_tokens`] can ask the backend for an exact count.
    pub fn supports_token_counting(&self) -> bool {
        match self {
            Self::OpenAiChat(provider) => provider.supports_token_counting(),
        }
    }

    /// Count the request's input tokens with the backend's own tokenizer.
    pub async fn count_tokens(&self, request: &CompletionRequest) -> Result<TokenCount> {
        match self {
            Self::OpenAiChat(provider) => provider.count_tokens(request).await,
        }
    }

    /// Dropping this future or the returned stream cancels its network work.
    pub async fn stream(&self, request: CompletionRequest) -> Result<CompletionStream> {
        match self {
            Self::OpenAiChat(provider) => provider.stream(request).await,
        }
    }

    pub async fn complete(&self, request: CompletionRequest) -> Result<AssistantResponse> {
        match self {
            Self::OpenAiChat(provider) => provider.complete(request).await,
        }
    }

    /// The reasoning level a summary request asks for: off where the model
    /// takes a level, none otherwise.
    pub fn summary_reasoning(&self) -> Option<ReasoningLevel> {
        match self {
            Self::OpenAiChat(provider) => provider
                .profile()
                .qwen_reasoning
                .then_some(ReasoningLevel::Off),
        }
    }

    /// The output limit a request sends, given the policy's output reserve
    /// and the request's estimated input tokens, or `None` to send none.
    /// Chat Completions always sends the reserve, so local requests keep
    /// their bytes; a hosted provider can size the limit from the input.
    pub fn request_output_tokens(&self, output_reserve: u64, _input_tokens: u64) -> Option<u64> {
        match self {
            Self::OpenAiChat(_) => Some(output_reserve),
        }
    }

    /// The provider for a private chat: nothing the request carries is
    /// cached for later reuse where the backend allows it.
    pub fn without_cache_store(self) -> Self {
        match self {
            Self::OpenAiChat(provider) => Self::OpenAiChat(provider.without_cache_store()),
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
}
