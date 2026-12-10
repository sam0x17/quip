//! The OpenAI Responses API (EP §5.3): the provider, its request builder,
//! the SSE event mapper and the error classifier, for any endpoint that
//! speaks the public Responses shape.

pub mod error;
mod provider;
pub mod request;
pub mod sse;

pub use provider::{
    RESPONSES_PATH, ResponsesMemory, ResponsesProvider, ResponsesSettings, ResponsesStream,
};
