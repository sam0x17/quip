//! The Anthropic Messages API (EP §5.2): the provider, its request builder,
//! the SSE event mapper, the error classifier, what a model supports and
//! what Quip remembers per endpoint.

pub mod discovery;
pub mod error;
pub mod memory;
pub mod model;
mod provider;
pub mod request;
pub mod sse;
mod stream;

pub(crate) use provider::Opened;
pub use provider::{
    AnthropicProvider, AnthropicSettings, COUNT_TOKENS_TIMEOUT, DISCOVERY_TIMEOUT, PROBE_TIMEOUT,
    Reachability, RefusalFallback, RefusalRoute, UNKNOWN_API_WINDOW,
};
pub use stream::AnthropicStream;
