//! Bounded local-model transports and pinned capability profiles.
#![doc = include_str!("../README.md")]

mod assembler;
pub mod catalog;
mod classify;
pub mod control_tokens;
pub mod download;
mod provider;
mod request;
mod sse;
mod token_count;
mod types;
pub mod vision;

pub use classify::MAX_RETRY_AFTER_MS;
pub use provider::{CompletionStream, EndpointConfig, OpenAiProvider, ProxyPolicy};
pub use request::{CompletionRequest, ImageFrame, ImageSource, RequestMessage, UserContent};
pub use types::*;
