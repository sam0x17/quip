//! Responses SSE events to `ModelEvent`s (EP §5.3.3), following Codex
//! 0.175's `codex-api/src/sse/responses.rs`.
//!
//! [`EventMapper::on_event`] takes one parsed event at a time and also
//! assembles the response: [`EventMapper::finish`] returns the executable
//! message, and [`EventMapper::partial`] what streamed so far. Output items
//! are kept by `output_index`, so the response's parts keep the order the
//! model produced them in.
//!
//! | Event | Events emitted |
//! | --- | --- |
//! | `response.created` | nothing; the served model is kept |
//! | `response.output_item.added` | `Boundary`; a `function_call` adds a `ToolCallFragment` with its call id and name |
//! | `response.output_text.delta`, `response.refusal.delta` | `Text` |
//! | `response.reasoning_summary_text.delta` | `Thinking`; a new `summary_index` adds `"\n\n"` first |
//! | `response.reasoning_text.delta` | `Thinking` (raw reasoning from some compatible servers) |
//! | `response.function_call_arguments.delta` | `ToolCallFragment` with the partial JSON |
//! | `response.output_item.done` | a reasoning item's `Seal`; a message's or reasoning's text when none streamed; final arguments win except for secret tools, which require agreement |
//! | `response.completed` | `Usage`, `Finish(ToolCalls)` after any call, else `Finish(Stop)` |
//! | `response.incomplete` | `Usage`, `Finish(Length)`, `Finish(ContentFilter)` or `Finish(Other)` |
//! | `response.failed`, `error` | an error (EP §9.1) |
//! | another `*_call` item | a `Protocol` error: Quip declares only function tools |
//! | anything else | nothing; an unknown type is counted |
//!
//! A message's `id` and `phase` and a call's `id` are kept, from the
//! item's `added` or, overriding it, its `done`, as the part's
//! [`ItemTag`], so a later request can send the item back as it came
//! (EP §5.3.1). An id that is not a plain id and a phase that is not a
//! plain code are dropped.
//!
//! Usage: `input = input_tokens − cached_tokens`, `cache_read =
//! cached_tokens`, `cache_write = 0`, `output = output_tokens` (reasoning
//! included).

use super::error::ApiError;
use super::request::{plain_item_id, plain_phase};
use crate::{
    AssistantPart, AssistantResponse, BlockKind, ErrorKind, FinishReason, ModelError, ModelEvent,
    PartialResponse, PartialToolCall, Result, StreamLimits, ToolCall, TransientCause,
    external::http::{EndpointKey, provider_code},
    types::{valid_tool_call_id, valid_tool_name},
    wire::{common::ProviderScrub, seals::MAX_SEAL_BYTES, stream::StreamMapper},
};
use quip_types::{ItemTag, ReasoningSeal, SealFamily, SealKind, TokenUsage};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};

/// What separates two summary parts of one reasoning item.
pub const SUMMARY_SEPARATOR: &str = "\n\n";

/// Events Quip reads nothing from, which are not counted as unknown.
const IGNORED_EVENTS: [&str; 11] = [
    "response.in_progress",
    "response.queued",
    "response.content_part.added",
    "response.content_part.done",
    "response.output_text.done",
    "response.output_text.annotation.added",
    "response.refusal.done",
    "response.reasoning_summary_part.added",
    "response.reasoning_summary_part.done",
    "response.reasoning_summary_text.done",
    "response.reasoning_text.done",
];

/// How the response ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EndReason {
    /// `response.completed`.
    Completed,
    /// `response.incomplete` for `max_output_tokens`.
    MaxOutputTokens,
    /// `response.incomplete` for `content_filter`.
    ContentFilter,
    /// `response.incomplete` for another reason, such as `interrupted`.
    Incomplete(String),
}

impl EndReason {
    fn finish_reason(&self, calls: bool) -> FinishReason {
        match self {
            Self::Completed if calls => FinishReason::ToolCalls,
            Self::Completed => FinishReason::Stop,
            Self::MaxOutputTokens => FinishReason::Length,
            Self::ContentFilter => FinishReason::ContentFilter,
            Self::Incomplete(reason) => FinishReason::Other(reason.clone()),
        }
    }
}

/// The message a content filter's stop shows.
pub const CONTENT_FILTER_MESSAGE: &str = "Codex stopped the response (content_filter)";

#[derive(Debug)]
enum Item {
    Reasoning {
        text: String,
        summary_index: Option<u64>,
        seal: Option<Box<ReasoningSeal>>,
    },
    Message {
        text: String,
        tag: ItemTag,
    },
    Call {
        /// The call's position among the response's tool calls.
        call: usize,
        tag: ItemTag,
    },
}

impl Item {
    /// Takes the `id` and `phase` `item` names, keeping what it leaves out.
    fn read_tag(&mut self, item: &Map<String, Value>) {
        let (tag, message) = match self {
            Self::Message { tag, .. } => (tag, true),
            Self::Call { tag, .. } => (tag, false),
            Self::Reasoning { .. } => return,
        };
        if let Some(id) = Some(text(item, "id")).filter(|id| plain_item_id(id)) {
            tag.id = Some(id.to_owned());
        }
        if message
            && let Some(phase) = item
                .get("phase")
                .and_then(Value::as_str)
                .filter(|phase| plain_phase(phase))
        {
            tag.phase = Some(phase.to_owned());
        }
    }
}

/// Maps one response's events and assembles it.
#[derive(Debug)]
pub struct EventMapper {
    model: String,
    served_model: Option<String>,
    endpoint: EndpointKey,
    limits: StreamLimits,
    items: BTreeMap<u64, Item>,
    partial: PartialResponse,
    withheld: crate::secret_use::Withheld,
    end: Option<EndReason>,
    unknown_events: usize,
    retained: usize,
    scrub: ProviderScrub,
}

impl EventMapper {
    /// A mapper for a response from `model` at `endpoint`, whose seals carry
    /// the requested model and the endpoint's key, which is what replay
    /// compares (EP §5.4.3). Provider text is scrubbed of credential shapes
    /// only until [`Self::with_scrub`] gives it the endpoint's secrets.
    pub fn new(model: &str, endpoint: EndpointKey, limits: StreamLimits) -> Self {
        Self {
            model: model.to_owned(),
            served_model: None,
            endpoint,
            limits,
            items: BTreeMap::new(),
            partial: PartialResponse::default(),
            withheld: Default::default(),
            end: None,
            unknown_events: 0,
            retained: 0,
            scrub: ProviderScrub::patterns(),
        }
    }

    /// Scrubs provider text, such as a failed response's message, with
    /// `scrub` before it is cut.
    pub fn with_scrub(mut self, scrub: ProviderScrub) -> Self {
        self.scrub = scrub;
        self
    }

    /// What streamed so far. Never executable.
    pub fn partial(&self) -> &PartialResponse {
        &self.partial
    }

    /// The model id the response named.
    pub fn served_model(&self) -> Option<&str> {
        self.served_model.as_deref()
    }

    pub fn end_reason(&self) -> Option<&EndReason> {
        self.end.as_ref()
    }

    /// Whether `response.completed` or `response.incomplete` arrived.
    pub fn is_complete(&self) -> bool {
        self.end.is_some()
    }

    /// Whether any content arrived, so a failure is mid-stream.
    pub fn has_output(&self) -> bool {
        !self.partial.text.is_empty()
            || !self.partial.thinking.is_empty()
            || !self.partial.tool_calls.is_empty()
    }

    /// Events of a type the mapper doesn't know, which it ignored.
    pub fn unknown_events(&self) -> usize {
        self.unknown_events
    }

    /// The usage reported so far.
    pub fn usage(&self) -> &TokenUsage {
        &self.partial.usage
    }

    /// Maps one parsed event. A failed response, an `error` event or a
    /// malformed event fails the stream; the partial response stays
    /// readable.
    pub fn on_event(&mut self, event: &Value) -> Result<Vec<ModelEvent>> {
        let event = event
            .as_object()
            .ok_or_else(|| protocol("an SSE event is not a JSON object"))?;
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        let mut events = Vec::new();
        let known = matches!(
            kind,
            "response.created"
                | "response.output_item.added"
                | "response.output_item.done"
                | "response.output_text.delta"
                | "response.refusal.delta"
                | "response.reasoning_summary_text.delta"
                | "response.reasoning_text.delta"
                | "response.function_call_arguments.delta"
                | "response.completed"
                | "response.incomplete"
                | "response.failed"
                | "error"
        );
        if self.is_complete() {
            if known {
                return Err(protocol("an SSE event followed the end of the response"));
            }
            return Ok(events);
        }
        match kind {
            "response.created" => self.read_model(event.get("response")),
            "response.output_item.added" => self.item_added(event, &mut events)?,
            "response.output_item.done" => self.item_done(event, &mut events)?,
            "response.output_text.delta" | "response.refusal.delta" => {
                let index = output_index(event)?;
                let delta = field(event, "delta");
                self.message(index, &mut events)?;
                self.append_text(index, delta, &mut events)?;
            }
            "response.reasoning_summary_text.delta" => {
                let index = output_index(event)?;
                let summary = event.get("summary_index").and_then(Value::as_u64);
                self.reasoning(index, &mut events)?;
                self.append_summary(
                    index,
                    summary.unwrap_or(0),
                    field(event, "delta"),
                    &mut events,
                )?;
            }
            "response.reasoning_text.delta" => {
                let index = output_index(event)?;
                self.reasoning(index, &mut events)?;
                self.append_thinking(index, field(event, "delta"), &mut events)?;
            }
            "response.function_call_arguments.delta" => {
                let index = output_index(event)?;
                let Some(Item::Call { call, .. }) = self.items.get(&index) else {
                    return Err(protocol(
                        "function call arguments arrived for no function call",
                    ));
                };
                let call = *call;
                if crate::secret_use::protected(&self.partial.tool_calls[call].name)
                    && !event.get("delta").is_some_and(Value::is_string)
                {
                    return Err(crate::secret_use::invalid());
                }
                self.append_arguments(call, field(event, "delta"), &mut events)?;
            }
            "response.function_call_arguments.done" => {
                if let Some(Item::Call { call, .. }) = event
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .and_then(|index| self.items.get(&index))
                    && crate::secret_use::protected(&self.partial.tool_calls[*call].name)
                {
                    // This event normally supplies no executable input.
                    // Only cross-check it against an existing stream.
                    if self
                        .withheld
                        .raw(&self.partial.tool_calls[*call])
                        .is_empty()
                    {
                        return Err(crate::secret_use::invalid());
                    }
                    self.check_final(*call, event)?;
                }
            }
            "response.completed" | "response.incomplete" => self.end(kind, event, &mut events),
            "response.failed" => {
                return Err(
                    ApiError::from_failed(event).stream_error(self.has_output(), &self.scrub)
                );
            }
            "error" => {
                return Err(
                    ApiError::from_event(event).stream_error(self.has_output(), &self.scrub)
                );
            }
            _ if IGNORED_EVENTS.contains(&kind) => {}
            _ => self.unknown_events = self.unknown_events.saturating_add(1),
        }
        Ok(events)
    }

    fn read_model(&mut self, response: Option<&Value>) {
        if let Some(model) = response
            .and_then(|response| response.get("model"))
            .and_then(Value::as_str)
            .and_then(provider_code)
        {
            self.served_model = Some(model);
        }
    }

    fn item_added(
        &mut self,
        event: &Map<String, Value>,
        events: &mut Vec<ModelEvent>,
    ) -> Result<()> {
        let index = output_index(event)?;
        let item = output_item(event)?;
        if self.items.contains_key(&index) {
            return Err(protocol("an output index was reused"));
        }
        match item_type(item) {
            "reasoning" => self.reasoning(index, events),
            "message" => {
                self.message(index, events)?;
                self.read_tag(index, item);
                Ok(())
            }
            "function_call" => {
                let call = self.call(index, item, events)?;
                if crate::secret_use::protected(&self.partial.tool_calls[call].name)
                    && item.get("arguments").is_some_and(|v| !v.is_string())
                {
                    return Err(crate::secret_use::invalid());
                }
                let arguments = text(item, "arguments");
                self.append_arguments(call, arguments, events)
            }
            other => self.other_item(other),
        }
    }

    /// Keeps the id and phase of the message or call at `index`.
    fn read_tag(&mut self, index: u64, item: &Map<String, Value>) {
        if let Some(own) = self.items.get_mut(&index) {
            own.read_tag(item);
        }
    }

    fn item_done(
        &mut self,
        event: &Map<String, Value>,
        events: &mut Vec<ModelEvent>,
    ) -> Result<()> {
        let index = output_index(event)?;
        let item = output_item(event)?;
        match item_type(item) {
            "reasoning" => {
                self.reasoning(index, events)?;
                let summary: Vec<String> = item
                    .get("summary")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter(|part| part.get("type").and_then(Value::as_str) == Some("summary_text"))
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .map(str::to_owned)
                    .collect();
                if matches!(self.items.get(&index), Some(Item::Reasoning { text, .. }) if text.is_empty())
                {
                    // Nothing streamed: the summary is the item's text.
                    self.append_thinking(index, &summary.join(SUMMARY_SEPARATOR), events)?;
                }
                let payload = text(item, "encrypted_content");
                let size = payload.len() + summary.iter().map(String::len).sum::<usize>();
                if payload.is_empty() || size > MAX_SEAL_BYTES {
                    // No seal: the thinking stays readable, unsealed.
                    return Ok(());
                }
                let seal = Box::new(ReasoningSeal {
                    family: SealFamily::OpenAiResponses,
                    model: self.model.clone(),
                    endpoint: self.endpoint.as_str().to_owned(),
                    kind: SealKind::Encrypted,
                    payload: payload.to_owned(),
                    item_id: Some(text(item, "id"))
                        .filter(|id| plain_item_id(id))
                        .map(str::to_owned),
                    summary,
                });
                self.charge(seal.payload.len())?;
                events.push(ModelEvent::Seal(seal.clone()));
                if let Some(Item::Reasoning { seal: slot, .. }) = self.items.get_mut(&index) {
                    *slot = Some(seal);
                }
                Ok(())
            }
            "message" => {
                self.message(index, events)?;
                self.read_tag(index, item);
                if matches!(self.items.get(&index), Some(Item::Message { text, .. }) if text.is_empty())
                {
                    let content: String = item
                        .get("content")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|part| match part.get("type").and_then(Value::as_str) {
                            Some("output_text") => part.get("text").and_then(Value::as_str),
                            Some("refusal") => part.get("refusal").and_then(Value::as_str),
                            _ => None,
                        })
                        .collect();
                    self.append_text(index, &content, events)?;
                }
                Ok(())
            }
            "function_call" => {
                let call = match self.items.get(&index) {
                    Some(Item::Call { call, .. }) => *call,
                    Some(_) => return Err(protocol("an output item changed its type")),
                    None => self.call(index, item, events)?,
                };
                self.read_tag(index, item);
                let partial = &mut self.partial.tool_calls[call];
                if partial.name.is_empty() {
                    if crate::secret_use::protected(text(item, "name")) {
                        // Earlier deltas arrived without a tool identity.
                        return Err(crate::secret_use::invalid());
                    }
                    text(item, "name").clone_into(&mut partial.name);
                    // Resolve any arguments that arrived before the name.
                    self.withheld
                        .append(partial, "", self.limits.tool_argument_bytes, false)?;
                }
                if partial.id.is_empty() {
                    text(item, "call_id").clone_into(&mut partial.id);
                }
                if crate::secret_use::protected(&partial.name)
                    || crate::secret_use::protected(text(item, "name"))
                {
                    return self.check_final(call, item);
                }
                // The final arguments are authoritative.
                if let Some(arguments) = item.get("arguments").and_then(Value::as_str)
                    && arguments != partial.arguments
                {
                    if arguments.len() > self.limits.tool_argument_bytes {
                        return Err(argument_limit());
                    }
                    arguments.clone_into(&mut partial.arguments);
                }
                Ok(())
            }
            other => self.other_item(other),
        }
    }

    /// A second copy cannot replace a protected call's streamed identity
    /// or arguments, including malformed JSON that a final copy corrected.
    fn check_final(&mut self, call: usize, item: &Map<String, Value>) -> Result<()> {
        let partial = &mut self.partial.tool_calls[call];
        if item
            .get("name")
            .is_some_and(|v| v.as_str() != Some(partial.name.as_str()))
            || item
                .get("call_id")
                .is_some_and(|v| v.as_str() != Some(partial.id.as_str()))
        {
            return Err(crate::secret_use::invalid());
        }
        let raw = item
            .get("arguments")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(crate::secret_use::invalid)?;
        let prior = self.withheld.raw(partial);
        if prior.is_empty() {
            self.withheld
                .append(partial, raw, self.limits.tool_argument_bytes, false)?;
        } else if raw != prior {
            return Err(crate::secret_use::invalid());
        }
        Ok(())
    }

    /// An item of another type: a tool call Quip never declared fails the
    /// stream, anything else is ignored.
    fn other_item(&mut self, kind: &str) -> Result<()> {
        if kind.ends_with("_call") {
            let kind = provider_code(&self.scrub.scrub(kind)).unwrap_or_else(|| "tool call".into());
            return Err(ModelError::new(
                ErrorKind::Protocol,
                format!("unexpected {kind} item"),
            ));
        }
        self.unknown_events = self.unknown_events.saturating_add(1);
        Ok(())
    }

    /// The reasoning item at `index`, started if new.
    fn reasoning(&mut self, index: u64, events: &mut Vec<ModelEvent>) -> Result<()> {
        match self.items.get(&index) {
            Some(Item::Reasoning { .. }) => Ok(()),
            Some(_) => Err(protocol("an output item event doesn't match its item")),
            None => {
                events.push(ModelEvent::Boundary(BlockKind::Thinking));
                self.items.insert(
                    index,
                    Item::Reasoning {
                        text: String::new(),
                        summary_index: None,
                        seal: None,
                    },
                );
                Ok(())
            }
        }
    }

    /// The message item at `index`, started if new.
    fn message(&mut self, index: u64, events: &mut Vec<ModelEvent>) -> Result<()> {
        match self.items.get(&index) {
            Some(Item::Message { .. }) => Ok(()),
            Some(_) => Err(protocol("an output item event doesn't match its item")),
            None => {
                events.push(ModelEvent::Boundary(BlockKind::Text));
                self.items.insert(
                    index,
                    Item::Message {
                        text: String::new(),
                        tag: ItemTag::default(),
                    },
                );
                Ok(())
            }
        }
    }

    /// Starts the function call `item` at `index`.
    fn call(
        &mut self,
        index: u64,
        item: &Map<String, Value>,
        events: &mut Vec<ModelEvent>,
    ) -> Result<usize> {
        let call = self.partial.tool_calls.len();
        if call >= self.limits.tool_calls {
            return Err(ModelError::new(
                ErrorKind::LimitExceeded,
                "the response exceeded its tool call limit",
            ));
        }
        let id = text(item, "call_id").to_owned();
        let name = text(item, "name").to_owned();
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
        let mut own = Item::Call {
            call,
            tag: ItemTag::default(),
        };
        own.read_tag(item);
        self.items.insert(index, own);
        Ok(call)
    }

    fn append_text(&mut self, index: u64, text: &str, events: &mut Vec<ModelEvent>) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        self.charge(text.len())?;
        if self.partial.text.len() + text.len() > self.limits.output_text_bytes {
            return Err(limit());
        }
        if let Some(Item::Message { text: own, .. }) = self.items.get_mut(&index) {
            own.push_str(text);
        }
        self.partial.text.push_str(text);
        events.push(ModelEvent::Text(text.to_owned()));
        Ok(())
    }

    /// A summary delta: a new `summary_index` after text starts a new
    /// part, with [`SUMMARY_SEPARATOR`] first.
    fn append_summary(
        &mut self,
        index: u64,
        summary: u64,
        delta: &str,
        events: &mut Vec<ModelEvent>,
    ) -> Result<()> {
        let separate = match self.items.get_mut(&index) {
            Some(Item::Reasoning {
                text,
                summary_index,
                ..
            }) => {
                let separate =
                    summary_index.is_some_and(|last| last != summary) && !text.is_empty();
                *summary_index = Some(summary);
                separate
            }
            _ => false,
        };
        if separate {
            self.append_thinking(index, SUMMARY_SEPARATOR, events)?;
        }
        self.append_thinking(index, delta, events)
    }

    fn append_thinking(
        &mut self,
        index: u64,
        text: &str,
        events: &mut Vec<ModelEvent>,
    ) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        self.charge(text.len())?;
        if self.partial.thinking.len() + text.len() > self.limits.thinking_bytes {
            return Err(limit());
        }
        if let Some(Item::Reasoning { text: own, .. }) = self.items.get_mut(&index) {
            own.push_str(text);
        }
        self.partial.thinking.push_str(text);
        events.push(ModelEvent::Thinking(text.to_owned()));
        Ok(())
    }

    fn append_arguments(
        &mut self,
        call: usize,
        fragment: &str,
        events: &mut Vec<ModelEvent>,
    ) -> Result<()> {
        if fragment.is_empty() {
            return Ok(());
        }
        let arguments = self.withheld.append(
            &mut self.partial.tool_calls[call],
            fragment,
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

    fn end(&mut self, kind: &str, event: &Map<String, Value>, events: &mut Vec<ModelEvent>) {
        let response = event.get("response");
        self.read_model(response);
        if let Some(usage) = response
            .and_then(|response| response.get("usage"))
            .and_then(Value::as_object)
        {
            let count = |value: Option<&Value>| value.and_then(Value::as_u64).unwrap_or(0);
            let input = count(usage.get("input_tokens"));
            let cached = count(
                usage
                    .get("input_tokens_details")
                    .and_then(|details| details.get("cached_tokens")),
            );
            self.partial.usage = TokenUsage {
                input: input.saturating_sub(cached),
                output: count(usage.get("output_tokens")),
                cache_read: cached.min(input),
                cache_write: 0,
                generation: None,
            };
            events.push(ModelEvent::Usage(self.partial.usage.clone()));
        }
        let end = if kind == "response.completed" {
            EndReason::Completed
        } else {
            let reason = response
                .and_then(|response| response.get("incomplete_details"))
                .and_then(|details| details.get("reason"))
                .and_then(Value::as_str)
                .unwrap_or("");
            match reason {
                "max_output_tokens" => EndReason::MaxOutputTokens,
                "content_filter" => EndReason::ContentFilter,
                other => EndReason::Incomplete(
                    provider_code(&self.scrub.scrub(other)).unwrap_or_else(|| "incomplete".into()),
                ),
            }
        };
        let finish = end.finish_reason(!self.partial.tool_calls.is_empty());
        self.partial.finish_reason = Some(finish.clone());
        self.end = Some(end);
        events.push(ModelEvent::Finish(finish));
    }

    fn charge(&mut self, bytes: usize) -> Result<()> {
        self.retained = self.retained.saturating_add(bytes);
        if self.retained > self.limits.aggregate_bytes {
            return Err(limit());
        }
        Ok(())
    }

    /// The executable response once the response ended.
    ///
    /// - `response.completed` finishes `ToolCalls` after any function call,
    ///   else `Stop`.
    /// - `max_output_tokens` fails `Truncated`, with the partial's finish
    ///   `Length`, as the other providers do.
    /// - `content_filter` finishes `ContentFilter` with
    ///   [`AssistantResponse::refusal`] set: a terminal turn, not an error,
    ///   whose tool calls are never executable.
    /// - Another incomplete reason, such as `interrupted`, fails as a
    ///   transient truncated stream, so the request is retried.
    pub fn finish(&self) -> Result<AssistantResponse> {
        let Some(end) = &self.end else {
            return Err(ModelError::transient(
                ErrorKind::UncertainResponse,
                "the stream ended before response.completed",
                TransientCause::StreamTruncated,
            ));
        };
        let mut refusal = None;
        match end {
            EndReason::MaxOutputTokens => {
                return Err(ModelError::new(
                    ErrorKind::Truncated,
                    "model output reached its length limit",
                ));
            }
            EndReason::Incomplete(reason) => {
                return Err(ModelError {
                    provider_code: Some(reason.clone()),
                    ..ModelError::transient(
                        ErrorKind::UncertainResponse,
                        format!("the response ended incomplete ({reason})"),
                        TransientCause::StreamTruncated,
                    )
                });
            }
            EndReason::ContentFilter => refusal = Some(CONTENT_FILTER_MESSAGE.to_owned()),
            EndReason::Completed => {}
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
        let mut parts = Vec::with_capacity(self.items.len());
        for item in self.items.values() {
            match item {
                Item::Message { text, .. } if text.is_empty() => {}
                Item::Message { text, tag } => parts.push(AssistantPart::Text {
                    text: text.clone(),
                    item: tag.clone().boxed(),
                }),
                Item::Reasoning {
                    text, seal: None, ..
                } if text.is_empty() => {}
                Item::Reasoning { text, seal, .. } => parts.push(AssistantPart::Thinking {
                    text: text.clone(),
                    seal: seal.clone(),
                }),
                Item::Call { call, tag } => {
                    if let Some(call) = calls.get(*call) {
                        parts.push(AssistantPart::ToolCall {
                            call: call.clone(),
                            item: tag.clone().boxed(),
                        });
                    }
                }
            }
        }
        Ok(AssistantResponse {
            text: self.partial.text.clone(),
            thinking: self.partial.thinking.clone(),
            tool_calls: calls,
            usage: self.partial.usage.clone(),
            finish_reason: end.finish_reason(!self.partial.tool_calls.is_empty()),
            parts,
            refusal,
        })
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
        "the stream ended before response.completed"
    }
}

fn output_index(event: &Map<String, Value>) -> Result<u64> {
    event
        .get("output_index")
        .and_then(Value::as_u64)
        .ok_or_else(|| protocol("an output item event has no output_index"))
}

fn output_item(event: &Map<String, Value>) -> Result<&Map<String, Value>> {
    event
        .get("item")
        .and_then(Value::as_object)
        .ok_or_else(|| protocol("an output item event has no item"))
}

fn item_type(item: &Map<String, Value>) -> &str {
    text(item, "type")
}

fn field<'a>(event: &'a Map<String, Value>, name: &str) -> &'a str {
    text(event, name)
}

fn text<'a>(object: &'a Map<String, Value>, name: &str) -> &'a str {
    object.get(name).and_then(Value::as_str).unwrap_or("")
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

fn argument_limit() -> ModelError {
    ModelError::new(
        ErrorKind::LimitExceeded,
        "tool call arguments exceeded their size limit",
    )
}

#[cfg(test)]
mod tests;
