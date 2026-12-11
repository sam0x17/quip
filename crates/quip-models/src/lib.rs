//! Bounded local-model transports and pinned capability profiles.
#![doc = include_str!("../README.md")]

mod assembler;
#[cfg(feature = "bench")]
#[doc(hidden)]
pub mod bench;
pub mod catalog;
mod classify;
pub mod download;
#[cfg(feature = "mirror")]
pub mod mirror;
mod provider;
mod request;
mod sse;
#[cfg(any(test, feature = "test-fixtures"))]
#[doc(hidden)]
pub mod test_http;
mod token_count;
mod types;
pub mod vision;

pub use classify::MAX_RETRY_AFTER_MS;
pub use provider::{CompletionStream, EndpointConfig, OpenAiProvider, ProxyPolicy};
pub use request::{CompletionRequest, ImageSource, RequestMessage, UserContent};
pub use types::*;
