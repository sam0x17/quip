//! One streamed response of a hosted wire provider: SSE framing, the wire's
//! event mapper and the stream's bounds.

use crate::{
    AssistantResponse, ErrorKind, ModelError, ModelEvent, PartialResponse, Result, StreamLimits,
    TransientCause,
    external::http::{HttpBody, HttpClient, provider_code},
    provider::{sse_error, timing::StreamTiming},
    sse::{SseDecoder, SseEvent},
};
use bytes::Bytes;
use serde_json::Value;
use std::{collections::VecDeque, fmt};

/// What one wire's event mapper gives the stream: it maps one parsed SSE
/// event at a time and assembles the response.
pub trait StreamMapper: fmt::Debug + Send {
    /// Maps one parsed event. An error fails the stream; the partial
    /// response stays readable.
    fn on_event(&mut self, event: &Value) -> Result<Vec<ModelEvent>>;
    /// Whether the event that ends the response arrived.
    fn is_complete(&self) -> bool;
    /// The executable response once complete.
    fn finish(&self) -> Result<AssistantResponse>;
    /// What streamed so far. Never executable.
    fn partial(&self) -> &PartialResponse;
    /// The model id the response named.
    fn served_model(&self) -> Option<&str>;
    /// The failure for a body that ends before the response is complete,
    /// such as "the stream ended before message_stop".
    fn ended_early(&self) -> &'static str;
}

/// Partial output stays readable after a failure; only
/// [`SseStream::result`] is executable.
pub struct SseStream<M> {
    pub(crate) timing: StreamTiming,
    body: Option<HttpBody>,
    decoder: SseDecoder,
    mapper: M,
    limits: StreamLimits,
    pending: VecDeque<SseEvent>,
    events: VecDeque<ModelEvent>,
    chunk: Bytes,
    offset: usize,
    wire_bytes: usize,
    event_count: usize,
    result: Option<AssistantResponse>,
    failure: Option<ModelError>,
    deferred_failure: Option<ModelError>,
    error_reported: bool,
    client: HttpClient,
    seals_stripped: bool,
}

impl<M> fmt::Debug for SseStream<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SseStream")
            .field("wire_bytes", &self.wire_bytes)
            .field("complete", &self.result.is_some())
            .field("failed", &self.failure.is_some())
            .field("seals_stripped", &self.seals_stripped)
            .finish()
    }
}

impl<M: StreamMapper> SseStream<M> {
    pub(crate) fn new(
        body: HttpBody,
        mapper: M,
        limits: StreamLimits,
        client: HttpClient,
        seals_stripped: bool,
    ) -> Self {
        Self {
            timing: StreamTiming::new(body.dispatched),
            body: Some(body),
            decoder: SseDecoder::new(limits.sse_line_bytes, limits.sse_event_bytes),
            mapper,
            limits,
            pending: VecDeque::new(),
            events: VecDeque::new(),
            chunk: Bytes::new(),
            offset: 0,
            wire_bytes: 0,
            event_count: 0,
            result: None,
            failure: None,
            deferred_failure: None,
            error_reported: false,
            client,
            seals_stripped,
        }
    }

    pub fn partial(&self) -> &PartialResponse {
        self.mapper.partial()
    }

    pub fn result(&self) -> Option<&AssistantResponse> {
        self.result.as_ref()
    }

    pub fn failure(&self) -> Option<&ModelError> {
        self.failure.as_ref()
    }

    /// Whether this response came from the strip-and-retry request, sent
    /// once without any seal after a 400 on the sealed one (EP §5.4.3). The
    /// runtime then advances the chat's `seal_epoch`.
    pub fn seals_stripped(&self) -> bool {
        self.seals_stripped
    }

    /// The model id the response named.
    pub fn served_model(&self) -> Option<&str> {
        self.mapper.served_model()
    }

    pub fn into_result(self) -> Result<AssistantResponse> {
        self.result.ok_or_else(|| {
            self.failure.unwrap_or_else(|| {
                ModelError::new(
                    ErrorKind::UncertainResponse,
                    "model stream has not completed",
                )
            })
        })
    }

    pub fn cancel(&mut self) {
        if self.result.is_none() && self.failure.is_none() {
            self.fail(ModelError::new(
                ErrorKind::Cancelled,
                "model request cancelled",
            ));
        }
    }

    fn fail(&mut self, mut error: ModelError) {
        // The mapper scrubbed provider text before cutting it; this pass
        // covers every other message too.
        error.message = self.client.scrub(&error.message);
        error.provider_code = error
            .provider_code
            .and_then(|code| provider_code(&self.client.scrub(&code)));
        self.body = None;
        self.chunk = Bytes::new();
        self.pending.clear();
        self.events.clear();
        self.deferred_failure = None;
        self.failure = Some(error);
    }

    fn finish(&mut self) {
        // The completion event ends the response: the connection is
        // released without waiting for the server to close it.
        self.body = None;
        self.chunk = Bytes::new();
        self.pending.clear();
        self.deferred_failure = None;
        match self.mapper.finish() {
            Ok(response) => self.result = Some(response),
            Err(error) => self.fail(error),
        }
    }

    pub async fn next_event(&mut self) -> Result<Option<ModelEvent>> {
        loop {
            if let Some(error) = &self.failure {
                if !self.error_reported {
                    self.error_reported = true;
                    return Err(error.clone());
                }
                return Ok(None);
            }
            if let Some(event) = self.events.pop_front() {
                self.timing.observe(&event);
                return Ok(Some(event));
            }
            if self.result.is_some() {
                return Ok(None);
            }
            if let Some(event) = self.pending.pop_front() {
                self.event_count = self.event_count.saturating_add(1);
                if self.event_count > self.limits.max_events {
                    self.fail(ModelError::new(
                        ErrorKind::LimitExceeded,
                        "model stream exceeded its event limit",
                    ));
                    continue;
                }
                match serde_json::from_str::<Value>(&event.data) {
                    Ok(value) => match self.mapper.on_event(&value) {
                        Ok(events) => {
                            self.events.extend(events);
                            if self.mapper.is_complete() {
                                self.finish();
                            }
                        }
                        Err(error) => self.fail(error),
                    },
                    Err(_) => self.fail(ModelError::new(
                        ErrorKind::Protocol,
                        "model stream contained invalid JSON",
                    )),
                }
                continue;
            }
            if self.offset < self.chunk.len() {
                // Bound decoder output allocation even for a large HTTP frame.
                let end = (self.offset + 16 * 1024).min(self.chunk.len());
                let mut events = Vec::new();
                let decoded = self
                    .decoder
                    .push_into(&self.chunk[self.offset..end], &mut events);
                self.pending.extend(events);
                self.offset = end;
                if let Err(error) = decoded {
                    self.deferred_failure = Some(sse_error(error));
                    self.body = None;
                    self.chunk = Bytes::new();
                }
                continue;
            }
            if let Some(error) = self.deferred_failure.take() {
                self.fail(error);
                continue;
            }
            self.chunk = Bytes::new();
            self.offset = 0;
            let Some(body) = self.body.as_mut() else {
                self.fail(ModelError::transient(
                    ErrorKind::UncertainResponse,
                    "model response ended without completion",
                    TransientCause::StreamTruncated,
                ));
                continue;
            };
            match self.timing.read(body.chunk()).await {
                Ok(Some(chunk)) => {
                    let remaining = self.limits.aggregate_bytes.saturating_sub(self.wire_bytes);
                    self.wire_bytes = self.wire_bytes.saturating_add(chunk.len());
                    if chunk.len() > remaining {
                        self.chunk = chunk.slice(..remaining);
                        self.body = None;
                        self.deferred_failure = Some(ModelError::new(
                            ErrorKind::LimitExceeded,
                            "model stream exceeded its byte limit",
                        ));
                    } else {
                        self.chunk = chunk;
                    }
                }
                Ok(None) => match self.decoder.finish() {
                    Err(error) => self.fail(sse_error(error)),
                    Ok(()) => {
                        let message = self.mapper.ended_early();
                        self.fail(ModelError::transient(
                            ErrorKind::UncertainResponse,
                            message,
                            TransientCause::StreamTruncated,
                        ))
                    }
                },
                Err(error) => {
                    let started = self.wire_bytes != 0;
                    self.fail(error.into_error(started));
                }
            }
        }
    }
}
