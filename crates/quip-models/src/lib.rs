//! Bounded local-model transports and pinned capability profiles.
#![doc = include_str!("../README.md")]

mod assembler;
#[cfg(feature = "bench")]
#[doc(hidden)]
pub mod bench;
pub mod catalog;
mod classify;
pub mod control_tokens;
pub mod download;
pub mod external;
#[cfg(feature = "mirror")]
pub mod mirror;
mod model_provider;
mod prompt_time;
mod provider;
mod request;
mod secret_use;
mod sse;
#[cfg(any(test, feature = "test-fixtures"))]
#[doc(hidden)]
pub mod test_http;
mod token_count;
mod types;
pub mod vision;
pub mod wire;

pub use classify::MAX_RETRY_AFTER_MS;
pub use model_provider::ModelProvider;
pub use prompt_time::PromptTimer;
pub use provider::{
    Answered, CompletionStream, EndpointConfig, LlamaSlot, OpenAiProvider, PromptProgress,
    ProxyPolicy,
};
pub use request::{
    ChatAssistant, CompletionRequest, ImageFrame, ImageSource, RequestMessage, UserContent,
};
pub use types::*;
