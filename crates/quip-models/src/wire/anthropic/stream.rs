//! One streamed Messages response.

use super::sse::EventMapper;
use crate::wire::stream::SseStream;

/// A streamed Messages response: SSE framing, the Messages event mapper and
/// the stream's bounds. Partial output stays readable after a failure; only
/// [`SseStream::result`] is executable.
pub type AnthropicStream = SseStream<EventMapper>;
