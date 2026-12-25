//! Anthropic SSE events to `ModelEvent`s (EP §5.2.4).
//!
//! [`EventMapper::on_event`] takes one parsed event at a time, so the direct
//! provider and the Claude-session transport (CT §8.1), whose `stream_event`
//! frames carry the same events, render through one mapping. The mapper
//! also assembles the response: [`EventMapper::finish`] returns the
//! executable message, and [`EventMapper::partial`] what streamed so far.
//!
//! | Event | Events emitted |
//! | --- | --- |
//! | `message_start` | `Usage` (input and cache counts); the served model is kept |
//! | `content_block_start` | `Boundary`; `redacted_thinking` adds its `Seal`; `tool_use` adds a `ToolCallFragment` with its id and name |
//! | `text_delta`, `thinking_delta` | `Text`, `Thinking` |
//! | `signature_delta` | nothing; accumulated for the block |
//! | `input_json_delta` | `ToolCallFragment` with the partial JSON |
//! | `content_block_stop` | a signed thinking block's `Seal` |
//! | `message_delta` | `Usage` (output), `Finish` |
//! | `message_stop` | nothing; the stream is complete |
//! | `ping` | nothing |
//! | `error` | an error (EP §9.1) |
//! | anything else | nothing; counted |

use super::error::{ApiError, ProviderScrub};
use crate::{
    AssistantPart, AssistantResponse, BlockKind, ErrorKind, FinishReason, ModelError, ModelEvent,
    PartialResponse, PartialToolCall, Result, StreamLimits, ToolCall, TransientCause,
    external::http::{EndpointKey, provider_code},
    types::{valid_tool_call_id, valid_tool_name},
    wire::stream::StreamMapper,
};
use quip_types::{ReasoningSeal, SealFamily, SealKind, TokenUsage};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};

pub use crate::wire::seals::MAX_SEAL_BYTES;

/// Why the model stopped, as the API said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    StopSequence,
    ToolUse,
    MaxTokens,
    /// The model declined; the category is `stop_details.category`.
    Refusal {
        category: Option<String>,
    },
    PauseTurn,
    ModelContextWindowExceeded,
    Other(String),
}

impl StopReason {
    /// The stop reason `message_delta` named. A refusal's category and an
    /// unknown reason are provider text: scrubbed, then bounded as codes.
    fn parse(reason: &str, details: Option<&Map<String, Value>>, scrub: &ProviderScrub) -> Self {
        let code = |text: &str| provider_code(&scrub.scrub(text));
        match reason {
            "end_turn" => Self::EndTurn,
            "stop_sequence" => Self::StopSequence,
            "tool_use" => Self::ToolUse,
            "max_tokens" => Self::MaxTokens,
            "refusal" => Self::Refusal {
                category: details
                    .and_then(|details| details.get("category"))
                    .and_then(Value::as_str)
                    .and_then(code),
            },
            "pause_turn" => Self::PauseTurn,
            "model_context_window_exceeded" => Self::ModelContextWindowExceeded,
            other => Self::Other(code(other).unwrap_or_else(|| "unknown".into())),
        }
    }

    /// The finish reason the stream reports.
    pub fn finish_reason(&self) -> FinishReason {
        match self {
            Self::EndTurn | Self::StopSequence => FinishReason::Stop,
            Self::ToolUse => FinishReason::ToolCalls,
            Self::MaxTokens => FinishReason::Length,
            Self::Refusal { .. } => FinishReason::ContentFilter,
            Self::PauseTurn => FinishReason::Other("pause_turn".into()),
            Self::ModelContextWindowExceeded => {
                FinishReason::Other("model_context_window_exceeded".into())
            }
            Self::Other(reason) => FinishReason::Other(reason.clone()),
        }
    }
}

/// The message a refusal shows: `Claude declined to continue (<category>)`.
pub fn refusal_message(category: Option<&str>) -> String {
    match category {
        Some(category) => format!("Claude declined to continue ({category})"),
        None => "Claude declined to continue".to_owned(),
    }
}

#[derive(Debug)]
enum Block {
    Text(String),
    Thinking {
        text: String,
        signature: String,
        /// The signature outgrew [`MAX_SEAL_BYTES`].
        oversized: bool,
        seal: Option<Box<ReasoningSeal>>,
    },
    Redacted(Box<ReasoningSeal>),
    /// A block with nothing to keep, such as redacted thinking without data.
    Skipped,
    ToolUse {
        /// The call's position among the response's tool calls.
        call: usize,
    },
}

/// Maps one response's events and assembles it.
#[derive(Debug)]
pub struct EventMapper {
    requested_model: String,
    served_model: Option<String>,
    endpoint: EndpointKey,
    limits: StreamLimits,
    blocks: BTreeMap<u64, Block>,
    open: Option<u64>,
    partial: PartialResponse,
    withheld: crate::secret_use::Withheld,
    stop: Option<StopReason>,
    started: bool,
    complete: bool,
    unknown_events: usize,
    retained: usize,
    scrub: ProviderScrub,
}

impl EventMapper {
    /// A mapper for a response from `model` at `endpoint`, whose seals carry
    /// the served model and the endpoint's key. Provider text is scrubbed of
    /// credential shapes only until [`Self::with_scrub`] gives it the
    /// endpoint's secrets.
    pub fn new(model: &str, endpoint: EndpointKey, limits: StreamLimits) -> Self {
        Self {
            requested_model: model.to_owned(),
            served_model: None,
            endpoint,
            limits,
            blocks: BTreeMap::new(),
            open: None,
            partial: PartialResponse::default(),
            withheld: Default::default(),
            stop: None,
            started: false,
            complete: false,
            unknown_events: 0,
            retained: 0,
            scrub: ProviderScrub::patterns(),
        }
    }

    /// Scrubs provider text, such as an `error` event's message, with
    /// `scrub` before it is cut.
    pub fn with_scrub(mut self, scrub: ProviderScrub) -> Self {
        self.scrub = scrub;
        self
    }

    /// What streamed so far. Never executable.
    pub fn partial(&self) -> &PartialResponse {
        &self.partial
    }

    /// The model id `message_start` named.
    pub fn served_model(&self) -> Option<&str> {
        self.served_model.as_deref()
    }

    pub fn stop_reason(&self) -> Option<&StopReason> {
        self.stop.as_ref()
    }

    /// Whether `message_stop` arrived.
    pub fn is_complete(&self) -> bool {
        self.complete
    }

    /// Whether any content or usage arrived, so a failure is mid-stream.
    pub fn has_output(&self) -> bool {
        !self.partial.text.is_empty()
            || !self.partial.thinking.is_empty()
            || !self.partial.tool_calls.is_empty()
    }

    /// Events of a type the mapper doesn't know, which it ignored.
    pub fn unknown_events(&self) -> usize {
        self.unknown_events
    }

    /// Maps one parsed event. An `error` event, or a malformed one, fails
    /// the stream; the partial response stays readable. An error's message
    /// is scrubbed with the mapper's scrubber before it is cut to 500
    /// characters.
    pub fn on_event(&mut self, event: &Value) -> Result<Vec<ModelEvent>> {
        let event = event
            .as_object()
            .ok_or_else(|| protocol("an SSE event is not a JSON object"))?;
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        if self.complete && kind != "ping" {
            return Err(protocol("an SSE event followed message_stop"));
        }
        let mut events = Vec::new();
        match kind {
            "message_start" => self.message_start(event, &mut events)?,
            "content_block_start" => self.block_start(event, &mut events)?,
            "content_block_delta" => self.block_delta(event, &mut events)?,
            "content_block_stop" => self.block_stop(event, &mut events)?,
            "message_delta" => self.message_delta(event, &mut events)?,
            "message_stop" => {
                if !self.started {
                    return Err(protocol("message_stop arrived before message_start"));
                }
                self.complete = true;
            }
            "ping" => {}
            "error" => {
                return Err(
                    ApiError::from_event(event).stream_error(self.has_output(), &self.scrub)
                );
            }
            _ => self.unknown_events = self.unknown_events.saturating_add(1),
        }
        Ok(events)
    }

    fn message_start(
        &mut self,
        event: &Map<String, Value>,
        events: &mut Vec<ModelEvent>,
    ) -> Result<()> {
        if self.started {
            return Err(protocol("a second message_start arrived"));
        }
        self.started = true;
        let message = event.get("message").and_then(Value::as_object);
        self.served_model = message
            .and_then(|message| message.get("model"))
            .and_then(Value::as_str)
            .and_then(provider_code);
        if let Some(usage) = message
            .and_then(|message| message.get("usage"))
            .and_then(Value::as_object)
        {
            self.merge_usage(usage);
            events.push(ModelEvent::Usage(self.partial.usage.clone()));
        }
        Ok(())
    }

    fn merge_usage(&mut self, usage: &Map<String, Value>) {
        let count = |name: &str| usage.get(name).and_then(Value::as_u64);
        let current = &mut self.partial.usage;
        if let Some(input) = count("input_tokens") {
            current.input = input;
        }
        if let Some(output) = count("output_tokens") {
            current.output = output;
        }
        if let Some(read) = count("cache_read_input_tokens") {
            current.cache_read = read;
        }
        if let Some(write) = count("cache_creation_input_tokens") {
            current.cache_write = write;
        }
    }

    fn index(event: &Map<String, Value>) -> Result<u64> {
        event
            .get("index")
            .and_then(Value::as_u64)
            .ok_or_else(|| protocol("a content block event has no index"))
    }

    fn block_start(
        &mut self,
        event: &Map<String, Value>,
        events: &mut Vec<ModelEvent>,
    ) -> Result<()> {
        if !self.started {
            return Err(protocol("a content block started before message_start"));
        }
        let index = Self::index(event)?;
        if self.blocks.contains_key(&index) {
            return Err(protocol("a content block index was reused"));
        }
        let block = event
            .get("content_block")
            .and_then(Value::as_object)
            .ok_or_else(|| protocol("content_block_start has no content block"))?;
        let text = |name: &str| block.get(name).and_then(Value::as_str).unwrap_or("");
        let started = match block.get("type").and_then(Value::as_str).unwrap_or("") {
            "text" => {
                events.push(ModelEvent::Boundary(BlockKind::Text));
                let mut block = Block::Text(String::new());
                self.append_text(&mut block, text("text"), events)?;
                block
            }
            "thinking" => {
                events.push(ModelEvent::Boundary(BlockKind::Thinking));
                let mut block = Block::Thinking {
                    text: String::new(),
                    signature: String::new(),
                    oversized: false,
                    seal: None,
                };
                self.append_thinking(&mut block, text("thinking"), events)?;
                Self::append_signature(&mut block, text("signature"));
                block
            }
            "redacted_thinking" => {
                events.push(ModelEvent::Boundary(BlockKind::Thinking));
                let data = text("data");
                if data.is_empty() || data.len() > MAX_SEAL_BYTES {
                    // Nothing to replay.
                    Block::Skipped
                } else {
                    let seal = self.seal(SealKind::Redacted, data.to_owned());
                    events.push(ModelEvent::Seal(seal.clone()));
                    Block::Redacted(seal)
                }
            }
            "tool_use" => {
                let call = self.partial.tool_calls.len();
                if call >= self.limits.tool_calls {
                    return Err(ModelError::new(
                        ErrorKind::LimitExceeded,
                        "the response exceeded its tool call limit",
                    ));
                }
                let id = text("id").to_owned();
                let name = text("name").to_owned();
                // A streamed tool starts with an empty input placeholder.
                // Only the subsequent raw deltas can supply its arguments.
                if crate::secret_use::protected(&name)
                    && let Some(input) = block.get("input")
                    && !input.as_object().is_some_and(Map::is_empty)
                {
                    return Err(crate::secret_use::invalid());
                }
                self.partial.tool_calls.push(PartialToolCall {
                    index: call as u32,
                    id: id.clone(),
                    name: name.clone(),
                    arguments: String::new(),
                });
                events.push(ModelEvent::Boundary(BlockKind::ToolCall));
                events.push(ModelEvent::ToolCallFragment {
                    index: call as u32,
                    id: Some(id),
                    name: Some(name),
                    arguments: String::new(),
                });
                Block::ToolUse { call }
            }
            _ => {
                // Server tool blocks and later block types: ignored.
                self.unknown_events = self.unknown_events.saturating_add(1);
                return Ok(());
            }
        };
        self.blocks.insert(index, started);
        self.open = Some(index);
        Ok(())
    }

    fn block_delta(
        &mut self,
        event: &Map<String, Value>,
        events: &mut Vec<ModelEvent>,
    ) -> Result<()> {
        let index = Self::index(event)?;
        let delta = event
            .get("delta")
            .and_then(Value::as_object)
            .ok_or_else(|| protocol("content_block_delta has no delta"))?;
        let field = |name: &str| delta.get(name).and_then(Value::as_str).unwrap_or("");
        let Some(mut block) = self.blocks.remove(&index) else {
            // A delta for an ignored block.
            self.unknown_events = self.unknown_events.saturating_add(1);
            return Ok(());
        };
        let result = match (
            delta.get("type").and_then(Value::as_str).unwrap_or(""),
            &mut block,
        ) {
            ("text_delta", Block::Text(_)) => self.append_text(&mut block, field("text"), events),
            ("thinking_delta", Block::Thinking { .. }) => {
                self.append_thinking(&mut block, field("thinking"), events)
            }
            ("signature_delta", Block::Thinking { .. }) => {
                Self::append_signature(&mut block, field("signature"));
                Ok(())
            }
            ("input_json_delta", Block::ToolUse { call }) => {
                let call = *call;
                let partial = &mut self.partial.tool_calls[call];
                if crate::secret_use::protected(&partial.name)
                    && !delta.get("partial_json").is_some_and(Value::is_string)
                {
                    return Err(crate::secret_use::invalid());
                }
                let arguments = self.withheld.append(
                    partial,
                    field("partial_json"),
                    self.limits.tool_argument_bytes,
                    false,
                )?;
                events.push(ModelEvent::ToolCallFragment {
                    index: call as u32,
                    id: None,
                    name: None,
                    arguments,
                });
                Ok(())
            }
            ("text_delta" | "thinking_delta" | "signature_delta" | "input_json_delta", _) => {
                Err(protocol("a content block delta doesn't match its block"))
            }
            _ => {
                // Citations and later delta types: ignored.
                self.unknown_events = self.unknown_events.saturating_add(1);
                Ok(())
            }
        };
        self.blocks.insert(index, block);
        result
    }

    fn block_stop(
        &mut self,
        event: &Map<String, Value>,
        events: &mut Vec<ModelEvent>,
    ) -> Result<()> {
        let index = Self::index(event)?;
        if self.open == Some(index) {
            self.open = None;
        }
        let payload = match self.blocks.get_mut(&index) {
            Some(Block::Thinking {
                signature,
                oversized: false,
                seal: None,
                ..
            }) if !signature.is_empty() => std::mem::take(signature),
            _ => return Ok(()),
        };
        let made = self.seal(SealKind::Signature, payload);
        events.push(ModelEvent::Seal(made.clone()));
        if let Some(Block::Thinking { seal, .. }) = self.blocks.get_mut(&index) {
            *seal = Some(made);
        }
        Ok(())
    }

    fn message_delta(
        &mut self,
        event: &Map<String, Value>,
        events: &mut Vec<ModelEvent>,
    ) -> Result<()> {
        if !self.started {
            return Err(protocol("message_delta arrived before message_start"));
        }
        if let Some(usage) = event.get("usage").and_then(Value::as_object) {
            self.merge_usage(usage);
            events.push(ModelEvent::Usage(self.partial.usage.clone()));
        }
        let delta = event.get("delta").and_then(Value::as_object);
        if let Some(reason) = delta
            .and_then(|delta| delta.get("stop_reason"))
            .and_then(Value::as_str)
        {
            if self.stop.is_some() {
                return Err(protocol("received more than one stop reason"));
            }
            let details = delta
                .and_then(|delta| delta.get("stop_details"))
                .and_then(Value::as_object);
            let stop = StopReason::parse(reason, details, &self.scrub);
            let finish = stop.finish_reason();
            self.partial.finish_reason = Some(finish.clone());
            self.stop = Some(stop);
            events.push(ModelEvent::Finish(finish));
        }
        Ok(())
    }

    fn append_text(
        &mut self,
        block: &mut Block,
        text: &str,
        events: &mut Vec<ModelEvent>,
    ) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        let Block::Text(own) = block else {
            return Ok(());
        };
        self.charge(text.len())?;
        if self.partial.text.len() + text.len() > self.limits.output_text_bytes {
            return Err(limit());
        }
        own.push_str(text);
        self.partial.text.push_str(text);
        events.push(ModelEvent::Text(text.to_owned()));
        Ok(())
    }

    fn append_thinking(
        &mut self,
        block: &mut Block,
        text: &str,
        events: &mut Vec<ModelEvent>,
    ) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        let Block::Thinking { text: own, .. } = block else {
            return Ok(());
        };
        self.charge(text.len())?;
        if self.partial.thinking.len() + text.len() > self.limits.thinking_bytes {
            return Err(limit());
        }
        own.push_str(text);
        self.partial.thinking.push_str(text);
        events.push(ModelEvent::Thinking(text.to_owned()));
        Ok(())
    }

    fn append_signature(block: &mut Block, fragment: &str) {
        if let Block::Thinking {
            signature,
            oversized,
            ..
        } = block
        {
            if *oversized || signature.len() + fragment.len() > MAX_SEAL_BYTES {
                *oversized = true;
                signature.clear();
            } else {
                signature.push_str(fragment);
            }
        }
    }

    fn charge(&mut self, bytes: usize) -> Result<()> {
        self.retained = self.retained.saturating_add(bytes);
        if self.retained > self.limits.aggregate_bytes {
            return Err(limit());
        }
        Ok(())
    }

    fn seal(&self, kind: SealKind, payload: String) -> Box<ReasoningSeal> {
        Box::new(ReasoningSeal {
            family: SealFamily::Anthropic,
            model: self
                .served_model
                .clone()
                .unwrap_or_else(|| self.requested_model.clone()),
            endpoint: self.endpoint.as_str().to_owned(),
            kind,
            payload,
            item_id: None,
            summary: Vec::new(),
        })
    }

    /// The executable response once `message_stop` arrived.
    ///
    /// - `end_turn` and `stop_sequence` finish `Stop`, `tool_use`
    ///   `ToolCalls`.
    /// - `refusal` finishes `ContentFilter` with
    ///   [`AssistantResponse::refusal`] set: a terminal turn, not an error.
    ///   Its tool calls are never executable: a refusal can cut a call off
    ///   mid-input, so they stay only in [`Self::partial`], for display.
    /// - `max_tokens` fails `Truncated`, with the partial's finish `Length`,
    ///   as Chat Completions does; `model_context_window_exceeded` fails
    ///   `ContextOverflow`.
    pub fn finish(&self) -> Result<AssistantResponse> {
        if !self.complete {
            return Err(ModelError::transient(
                ErrorKind::UncertainResponse,
                "the stream ended before message_stop",
                TransientCause::StreamTruncated,
            ));
        }
        let Some(stop) = &self.stop else {
            return Err(protocol("the response has no stop reason"));
        };
        let mut refusal = None;
        match stop {
            StopReason::MaxTokens => {
                return Err(ModelError::new(
                    ErrorKind::Truncated,
                    "model output reached its length limit",
                ));
            }
            StopReason::ModelContextWindowExceeded => {
                return Err(ModelError {
                    provider_code: Some("model_context_window_exceeded".into()),
                    ..ModelError::new(
                        ErrorKind::ContextOverflow,
                        "the conversation no longer fits the model's context window",
                    )
                });
            }
            StopReason::Refusal { category } => {
                refusal = Some(refusal_message(category.as_deref()))
            }
            _ => {}
        }
        let executable: &[PartialToolCall] = if refusal.is_some() {
            &[]
        } else {
            &self.partial.tool_calls
        };
        let mut ids = HashSet::new();
        let mut calls = Vec::with_capacity(executable.len());
        for call in executable {
            if !valid_tool_call_id(&call.id) || !valid_tool_name(&call.name) {
                return Err(protocol("a tool call has an invalid id or name"));
            }
            if !ids.insert(call.id.as_str()) {
                return Err(protocol("tool call ids are duplicated"));
            }
            let arguments = self.withheld.parse(call, true)?;
            if !arguments.is_object() {
                return Err(protocol("tool call arguments must be a JSON object"));
            }
            calls.push(ToolCall {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments,
            });
        }
        let mut parts = Vec::with_capacity(self.blocks.len());
        for block in self.blocks.values() {
            match block {
                Block::Skipped => {}
                Block::Text(text) if text.is_empty() => {}
                Block::Text(text) => parts.push(AssistantPart::text(text.clone())),
                Block::Thinking { text, seal, .. } => parts.push(AssistantPart::Thinking {
                    text: text.clone(),
                    seal: seal.clone(),
                }),
                Block::Redacted(seal) => parts.push(AssistantPart::Thinking {
                    text: String::new(),
                    seal: Some(seal.clone()),
                }),
                Block::ToolUse { call } => {
                    if let Some(call) = calls.get(*call) {
                        parts.push(AssistantPart::tool_call(call.clone()));
                    }
                }
            }
        }
        Ok(AssistantResponse {
            text: self.partial.text.clone(),
            thinking: self.partial.thinking.clone(),
            tool_calls: calls,
            usage: self.partial.usage.clone(),
            finish_reason: stop.finish_reason(),
            parts,
            refusal,
        })
    }

    /// The usage reported so far.
    pub fn usage(&self) -> &TokenUsage {
        &self.partial.usage
    }
}

impl StreamMapper for EventMapper {
    fn on_event(&mut self, event: &Value) -> Result<Vec<ModelEvent>> {
        EventMapper::on_event(self, event)
    }

    fn is_complete(&self) -> bool {
        EventMapper::is_complete(self)
    }

    fn finish(&self) -> Result<AssistantResponse> {
        EventMapper::finish(self)
    }

    fn partial(&self) -> &PartialResponse {
        EventMapper::partial(self)
    }

    fn served_model(&self) -> Option<&str> {
        EventMapper::served_model(self)
    }

    fn ended_early(&self) -> &'static str {
        "the stream ended before message_stop"
    }
}

fn protocol(message: &'static str) -> ModelError {
    ModelError::new(ErrorKind::Protocol, message)
}

fn limit() -> ModelError {
    ModelError::new(
        ErrorKind::LimitExceeded,
        "the response exceeded its size limit",
    )
}

#[cfg(test)]
mod tests;
