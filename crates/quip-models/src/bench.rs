//! The provider's stream and request stages, one at a time, for the
//! workspace's performance harness (`quip-bench`).
//!
//! Hidden and unstable: nothing outside the workspace's benchmarks should use
//! it. Each stage runs the code `OpenAiProvider` runs, under the default
//! [`StreamLimits`], without a network or a clock.

use crate::{
    AssistantResponse, CompletionRequest, ErrorKind, ModelError, ModelEvent, ProviderProfile,
    Result, StreamLimits, assembler::Assembler, request::encode_request, sse::SseDecoder,
    sse::SseEvent,
};

/// The most bytes the provider hands its SSE decoder at once, however large
/// the transport's chunk.
const DECODE_PIECE: usize = 16 * 1024;

/// Decoded SSE events, opaque outside this crate.
#[derive(Debug, Default)]
pub struct SseEvents(Vec<SseEvent>);

impl SseEvents {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Bytes of event data, the decoder's output.
    pub fn data_bytes(&self) -> usize {
        self.0.iter().map(|event| event.data.len()).sum()
    }
}

/// What a whole stream assembles to: the events a caller of `next_event`
/// receives, in order, and the validated response.
#[derive(Clone, Debug, PartialEq)]
pub struct Assembled {
    pub events: Vec<ModelEvent>,
    pub response: AssistantResponse,
}

/// Decodes a stream that arrives in `chunks`, feeding the decoder the same
/// pieces of at most 16 KiB the provider feeds it, then checks the end of the
/// stream as the provider does at end of file.
pub fn decode_sse<I>(chunks: I) -> Result<SseEvents>
where
    I: IntoIterator,
    I::Item: AsRef<[u8]>,
{
    let limits = StreamLimits::default();
    let mut decoder = SseDecoder::new(limits.sse_line_bytes, limits.sse_event_bytes);
    let mut events = Vec::new();
    for chunk in chunks {
        for piece in chunk.as_ref().chunks(DECODE_PIECE) {
            decoder
                .push_into(piece, &mut events)
                .map_err(|error| ModelError::new(ErrorKind::Protocol, error.to_string()))?;
        }
    }
    decoder
        .finish()
        .map_err(|error| ModelError::new(ErrorKind::Protocol, error.to_string()))?;
    Ok(SseEvents(events))
}

/// Assembles decoded events as the provider's `next_event` does: each event
/// counts against the event limit, `[DONE]` completes the response and ends
/// the stream, and every other event must be JSON for the assembler. A stream
/// that ends without `[DONE]` completes as it does for a profile that does
/// not require the marker. An error event fails the stream, though without
/// the provider's classification of its body.
pub fn assemble(events: &SseEvents) -> Result<Assembled> {
    let limits = StreamLimits::default();
    let mut assembler = Assembler::new(limits.clone());
    let mut output = Vec::new();
    for (count, event) in events.0.iter().enumerate() {
        if count >= limits.max_events {
            return Err(ModelError::new(
                ErrorKind::LimitExceeded,
                "model stream exceeded its event limit",
            ));
        }
        if event.data.trim() == "[DONE]" {
            break;
        }
        let value = serde_json::from_str::<serde_json::Value>(&event.data);
        if event.event.as_deref() == Some("error")
            || value
                .as_ref()
                .ok()
                .is_some_and(|value| value.get("error").is_some_and(|error| !error.is_null()))
        {
            return Err(ModelError::new(
                ErrorKind::Protocol,
                "model stream reported an error",
            ));
        }
        let value = value.map_err(|_| {
            ModelError::new(ErrorKind::Protocol, "model stream contained invalid JSON")
        })?;
        output.extend(assembler.push(value)?);
    }
    Ok(Assembled {
        events: output,
        response: assembler.finish()?,
    })
}

/// The request body the provider sends for `request` under `profile`.
pub fn request_body(request: &CompletionRequest, profile: &ProviderProfile) -> Result<Vec<u8>> {
    encode_request(request, profile, &StreamLimits::default())
}
