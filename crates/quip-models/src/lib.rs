//! Bounded local-model transports and pinned capability profiles.
#![doc = include_str!("../README.md")]

mod assembler;
pub mod catalog;
pub mod download;
mod provider;
mod request;
mod sse;
mod token_count;
mod types;
pub mod vision;

pub use provider::{CompletionStream, EndpointConfig, OpenAiProvider, ProxyPolicy};
pub use request::{CompletionRequest, ImageSource, RequestMessage, UserContent};
pub use types::*;
