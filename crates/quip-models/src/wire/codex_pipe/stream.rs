//! One pipe step's stream (CP §7, §8.1): the thread's notifications for the
//! step's turn, mapped onto `ModelEvent`s, with the model's tool calls held.
//!
//! The thread's output arrives as app-server notifications: text and
//! reasoning deltas keyed by item id, each output item exactly as the backend
//! sent it (`rawResponseItem/completed`), and the response's end with its
//! usage (`rawResponse/completed`). [`Adapter`] turns them into the Responses
//! events that the direct path's [`EventMapper`] reads, so both paths
//! assemble a response, seal reasoning and validate tool calls the same way:
//!
//! | Notification | Responses events |
//! | --- | --- |
//! | `item/agentMessage/delta` | `output_item.added` (a message) once per item, then `output_text.delta` |
//! | `item/reasoning/summaryTextDelta` | `output_item.added` (reasoning) once per item, then `reasoning_summary_text.delta` |
//! | `item/reasoning/textDelta` | the same, then `reasoning_text.delta` |
//! | `rawResponseItem/completed`, an assistant message or reasoning | `output_item.done` for the item its deltas started: by id, else the oldest of its kind not yet done |
//! | `rawResponseItem/completed`, a `function_call` | `output_item.added` and `output_item.done` with the arguments, the `quip` name decoded |
//! | `rawResponse/completed` | `response.completed` with the usage |
//!
//! Items Codex records itself, such as a cancelled call's output or the
//! `<turn_aborted>` marker, are not model output and are skipped. Items with
//! the turn id `auto-compact-0` are the pre-flight echoes of what Quip
//! injected (CP §12.1, milestone C2's audit); they are counted and skipped.
//!
//! **Tool calls.** The calls come from the raw `function_call` items. Each
//! `item/tool/call` request that follows is only the handle Codex waits on
//! for the answer: the step holds it and never answers it (CP §7). Once the
//! response is complete the step waits, at most [`SETTLE`], for a handle per
//! call, or for `turn/completed` when there are no calls, then ends and
//! releases the thread: its open turn is interrupted, which makes Codex
//! settle the held calls itself without sampling again, and the thread is
//! unsubscribed. A call outside the `quip` namespace means the purity
//! controls failed; it reaches Quip's loop as an unknown tool and is counted
//! ([`CodexPipeStream::foreign_calls`]).

use crate::{
    AssistantResponse, ErrorKind, ModelError, ModelEvent, PartialResponse, Result, StreamLimits,
    TransientCause,
    wire::{ids::wire_tool_name, responses::sse::EventMapper},
};
use quip_codex_pipe::{
    CloseReason, Connection, RequestId, ThreadEvent, ThreadEvents, ThreadId, ThreadNotification,
    TokenUsage, ToolCall as HandleCall, TurnError, TurnId, TurnStatus,
    tools::{NAMESPACE, decode_name},
};
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, VecDeque},
    fmt,
    sync::Arc,
    time::Duration,
};
use tokio::time::Instant;

/// How long a complete response waits for its calls' handles, or for
/// `turn/completed` when it has none, before the step ends anyway.
pub const SETTLE: Duration = Duration::from_secs(2);

/// The turn id Codex gives the pre-flight echoes of the thread's initial
/// context and the injected items.
pub const ECHO_TURN: &str = "auto-compact-0";

/// EP's reason code for a thread that isn't what Quip asked for.
pub const PURITY: &str = "codex.pipe_purity";

/// A held `item/tool/call` request: the handle a later step answers.
#[derive(Clone, Debug, PartialEq)]
pub struct HeldCall {
    /// The model's call id, as in the response's tool calls.
    pub call_id: String,
    /// The request's id, for the answer.
    pub request_id: RequestId,
    pub turn_id: TurnId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Message,
    Reasoning,
}

/// Maps one step's notifications onto Responses events (see the module
/// table).
#[derive(Debug, Default)]
pub(crate) struct Adapter {
    next_index: u64,
    /// Output items by Codex's item id.
    by_id: HashMap<String, (u64, Kind)>,
    /// Items started by deltas whose raw item hasn't arrived, oldest first.
    open: VecDeque<(u64, Kind)>,
    /// The call ids of the response's `quip` calls, in order.
    calls: Vec<String>,
    foreign: usize,
}

impl Adapter {
    fn index(&mut self) -> u64 {
        let index = self.next_index;
        self.next_index += 1;
        index
    }

    /// The item a delta belongs to, started on its first delta.
    fn delta_item(&mut self, item_id: &str, kind: Kind, events: &mut Vec<Value>) -> u64 {
        if let Some(&(index, _)) = self.by_id.get(item_id) {
            return index;
        }
        let index = self.index();
        self.by_id.insert(item_id.to_owned(), (index, kind));
        self.open.push_back((index, kind));
        let kind = match kind {
            Kind::Message => "message",
            Kind::Reasoning => "reasoning",
        };
        events.push(json!({
            "type": "response.output_item.added",
            "output_index": index,
            "item": {"type": kind, "id": item_id},
        }));
        index
    }

    pub(crate) fn agent_delta(&mut self, item_id: &str, delta: &str) -> Vec<Value> {
        let mut events = Vec::new();
        let index = self.delta_item(item_id, Kind::Message, &mut events);
        events.push(json!({
            "type": "response.output_text.delta",
            "output_index": index,
            "delta": delta,
        }));
        events
    }

    pub(crate) fn summary_delta(&mut self, item_id: &str, delta: &str, summary: i64) -> Vec<Value> {
        let mut events = Vec::new();
        let index = self.delta_item(item_id, Kind::Reasoning, &mut events);
        events.push(json!({
            "type": "response.reasoning_summary_text.delta",
            "output_index": index,
            "summary_index": summary.max(0),
            "delta": delta,
        }));
        events
    }

    pub(crate) fn reasoning_delta(&mut self, item_id: &str, delta: &str) -> Vec<Value> {
        let mut events = Vec::new();
        let index = self.delta_item(item_id, Kind::Reasoning, &mut events);
        events.push(json!({
            "type": "response.reasoning_text.delta",
            "output_index": index,
            "delta": delta,
        }));
        events
    }

    /// The raw output item `item`.
    pub(crate) fn raw_item(&mut self, item: &Value) -> Vec<Value> {
        let Some(object) = item.as_object() else {
            return Vec::new();
        };
        let kind = object.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "message" if object.get("role").and_then(Value::as_str) == Some("assistant") => {
                self.done(object, Kind::Message)
            }
            "reasoning" => self.done(object, Kind::Reasoning),
            "function_call" => self.call(object),
            // Codex's own records in the thread: a user or developer message
            // (such as `<turn_aborted>`) and a cancelled call's output.
            "message" | "function_call_output" => Vec::new(),
            // Anything else goes to the mapper, which fails on a tool item
            // Quip never declared and counts the rest as unknown.
            _ => {
                let index = self.index();
                vec![
                    json!({"type": "response.output_item.done", "output_index": index, "item": item}),
                ]
            }
        }
    }

    fn done(&mut self, item: &Map<String, Value>, kind: Kind) -> Vec<Value> {
        let id = item.get("id").and_then(Value::as_str);
        let known = id
            .and_then(|id| self.by_id.get(id))
            .filter(|(_, known)| *known == kind)
            .map(|&(index, _)| index);
        let index = known
            .or_else(|| {
                self.open
                    .iter()
                    .find(|(_, open)| *open == kind)
                    .map(|&(index, _)| index)
            })
            .unwrap_or_else(|| self.index());
        self.open.retain(|&(open, _)| open != index);
        vec![json!({"type": "response.output_item.done", "output_index": index, "item": item})]
    }

    fn call(&mut self, item: &Map<String, Value>) -> Vec<Value> {
        let index = self.index();
        let mut item = item.clone();
        let name = item.get("name").and_then(Value::as_str).unwrap_or("");
        let namespace = item.get("namespace").and_then(Value::as_str);
        let name = if namespace == Some(NAMESPACE) {
            if let Some(call_id) = item.get("call_id").and_then(Value::as_str) {
                self.calls.push(call_id.to_owned());
            }
            decode_name(name).into_owned()
        } else {
            self.foreign += 1;
            foreign_name(namespace, name)
        };
        item.insert("name".into(), Value::String(name));
        item.remove("namespace");
        vec![
            json!({"type": "response.output_item.added", "output_index": index, "item": item}),
            json!({"type": "response.output_item.done", "output_index": index, "item": item}),
        ]
    }

    pub(crate) fn completed(usage: Option<&TokenUsage>) -> Value {
        let mut response = Map::new();
        if let Some(usage) = usage {
            response.insert(
                "usage".into(),
                json!({
                    "input_tokens": usage.input_tokens.max(0),
                    "input_tokens_details": {"cached_tokens": usage.cached_input_tokens.max(0)},
                    "output_tokens": usage.output_tokens.max(0),
                }),
            );
        }
        json!({"type": "response.completed", "response": response})
    }
}

/// The name a call outside the `quip` namespace reaches Quip's loop under:
/// one no Quip tool has, so the loop answers it as an unknown tool.
pub fn foreign_name(namespace: Option<&str>, name: &str) -> String {
    let namespace = namespace.unwrap_or("none");
    wire_tool_name(&format!("codex_{namespace}__{name}")).into_owned()
}

enum State {
    /// Before the response completes.
    Streaming,
    /// The response is complete; waiting for the calls' handles, or for
    /// `turn/completed` without calls, until the deadline.
    Settling {
        response: Box<AssistantResponse>,
        deadline: Instant,
    },
    Done,
}

/// One pipe step. Partial output stays readable after a failure; only
/// [`Self::result`] is executable.
///
/// Dropping it, or ending it, releases the thread: the open turn is
/// interrupted and the thread unsubscribed, so held calls are never answered
/// and Codex settles them without sampling again.
pub struct CodexPipeStream {
    /// Kept so the connection outlives the step.
    _connection: Arc<Connection>,
    route: Option<ThreadEvents>,
    thread_id: ThreadId,
    turn_id: TurnId,
    adapter: Adapter,
    mapper: EventMapper,
    limits: StreamLimits,
    events: VecDeque<ModelEvent>,
    /// Events read before the turn started, handled first.
    queued: VecDeque<ThreadEvent>,
    state: State,
    result: Option<AssistantResponse>,
    failure: Option<ModelError>,
    error_reported: bool,
    event_count: usize,
    held: Vec<HeldCall>,
    echoes: usize,
}

impl fmt::Debug for CodexPipeStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodexPipeStream")
            .field("thread", &self.thread_id)
            .field("turn", &self.turn_id)
            .field("complete", &self.result.is_some())
            .field("failed", &self.failure.is_some())
            .field("held", &self.held.len())
            .finish()
    }
}

impl CodexPipeStream {
    pub(crate) fn new(
        connection: Arc<Connection>,
        route: ThreadEvents,
        turn_id: TurnId,
        mapper: EventMapper,
        limits: StreamLimits,
        queued: VecDeque<ThreadEvent>,
        echoes: usize,
    ) -> Self {
        Self {
            _connection: connection,
            thread_id: route.thread_id().clone(),
            route: Some(route),
            turn_id,
            adapter: Adapter::default(),
            mapper,
            limits,
            events: VecDeque::new(),
            queued,
            state: State::Streaming,
            result: None,
            failure: None,
            error_reported: false,
            event_count: 0,
            held: Vec::new(),
            echoes,
        }
    }

    /// The Codex thread the step ran on.
    pub fn thread_id(&self) -> &ThreadId {
        &self.thread_id
    }

    /// The step's turn.
    pub fn turn_id(&self) -> &TurnId {
        &self.turn_id
    }

    /// The held `item/tool/call` requests of the response's calls, in the
    /// order they arrived. None of them was answered.
    pub fn held_calls(&self) -> &[HeldCall] {
        &self.held
    }

    /// How many calls named a tool outside the `quip` namespace: a sign
    /// that the purity controls failed (CP §7).
    pub fn foreign_calls(&self) -> usize {
        self.adapter.foreign
    }

    /// How many pre-flight echoes arrived (CP §12.1).
    pub fn echoes(&self) -> usize {
        self.echoes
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

    /// Never: the pipe has no strip-and-retry yet (milestone C2).
    pub fn seals_stripped(&self) -> bool {
        false
    }

    pub fn into_result(self) -> Result<AssistantResponse> {
        let Self {
            result, failure, ..
        } = self;
        result.ok_or_else(|| {
            failure.unwrap_or_else(|| {
                ModelError::new(
                    ErrorKind::UncertainResponse,
                    "model stream has not completed",
                )
            })
        })
    }

    /// Records a cancellation, keeps the partial output and releases the
    /// thread.
    pub fn cancel(&mut self) {
        if self.result.is_none() && self.failure.is_none() {
            self.fail(ModelError::new(
                ErrorKind::Cancelled,
                "model request cancelled",
            ));
        }
    }

    fn fail(&mut self, error: ModelError) {
        self.route = None;
        self.queued.clear();
        self.events.clear();
        self.state = State::Done;
        self.failure = Some(error);
    }

    /// Ends the step with `response` and releases the thread.
    fn finish(&mut self, response: AssistantResponse) {
        self.route = None;
        self.queued.clear();
        self.state = State::Done;
        self.result = Some(response);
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
                return Ok(Some(event));
            }
            if self.result.is_some() {
                return Ok(None);
            }
            let event = match self.queued.pop_front() {
                Some(event) => Some(event),
                None => {
                    let Some(route) = self.route.as_mut() else {
                        self.fail(closed(false));
                        continue;
                    };
                    match &self.state {
                        State::Settling { deadline, .. } => {
                            match tokio::time::timeout_at(*deadline, route.recv()).await {
                                Ok(event) => event,
                                Err(_) => {
                                    self.settle_now();
                                    continue;
                                }
                            }
                        }
                        _ => route.recv().await,
                    }
                }
            };
            match event {
                Some(event) => self.handle(event),
                None => {
                    if matches!(self.state, State::Settling { .. }) {
                        self.settle_now();
                    } else {
                        let started = self.mapper.has_output();
                        self.fail(closed(started));
                    }
                }
            }
        }
    }

    fn handle(&mut self, event: ThreadEvent) {
        self.event_count = self.event_count.saturating_add(1);
        if self.event_count > self.limits.max_events {
            self.fail(ModelError::new(
                ErrorKind::LimitExceeded,
                "model stream exceeded its event limit",
            ));
            return;
        }
        match event {
            ThreadEvent::Closed(reason) => {
                if matches!(self.state, State::Settling { .. }) {
                    self.settle_now();
                } else {
                    let started = self.mapper.has_output();
                    self.fail(connection_lost(reason, started));
                }
            }
            ThreadEvent::ToolCall(call) => self.hold(call),
            ThreadEvent::Notification(note) => self.notification(note),
        }
    }

    fn hold(&mut self, call: HandleCall) {
        if call.turn_id != self.turn_id || self.held.iter().any(|held| held.call_id == call.call_id)
        {
            return;
        }
        self.held.push(HeldCall {
            call_id: call.call_id,
            request_id: call.request_id,
            turn_id: call.turn_id,
        });
        self.settle_if_ready();
    }

    fn ours(&mut self, turn_id: &TurnId) -> bool {
        if turn_id.as_str() == ECHO_TURN {
            self.echoes += 1;
            return false;
        }
        *turn_id == self.turn_id && matches!(self.state, State::Streaming)
    }

    fn notification(&mut self, note: ThreadNotification) {
        let events = match note {
            ThreadNotification::AgentMessageDelta {
                turn_id,
                item_id,
                delta,
            } if self.ours(&turn_id) => self.adapter.agent_delta(&item_id, &delta),
            ThreadNotification::ReasoningSummaryDelta {
                turn_id,
                item_id,
                delta,
                summary_index,
            } if self.ours(&turn_id) => self.adapter.summary_delta(&item_id, &delta, summary_index),
            ThreadNotification::ReasoningTextDelta {
                turn_id,
                item_id,
                delta,
                ..
            } if self.ours(&turn_id) => self.adapter.reasoning_delta(&item_id, &delta),
            ThreadNotification::RawItemCompleted { turn_id, item } if self.ours(&turn_id) => {
                self.adapter.raw_item(&item)
            }
            ThreadNotification::RawResponseCompleted { turn_id, usage, .. }
                if self.ours(&turn_id) =>
            {
                vec![Adapter::completed(usage.as_ref())]
            }
            ThreadNotification::TurnCompleted {
                turn_id,
                status,
                error,
            } if turn_id == self.turn_id => {
                self.turn_completed(status, error);
                return;
            }
            ThreadNotification::Error {
                turn_id,
                error,
                will_retry,
            } if turn_id == self.turn_id && !will_retry => {
                if matches!(self.state, State::Streaming) {
                    let started = self.mapper.has_output();
                    self.fail(turn_error(&error, started));
                }
                return;
            }
            ThreadNotification::McpServerStartup { .. } => {
                if matches!(self.state, State::Streaming) {
                    self.fail(purity("an MCP server started for the thread"));
                }
                return;
            }
            ThreadNotification::ThreadClosed => {
                if matches!(self.state, State::Settling { .. }) {
                    self.settle_now();
                } else {
                    let started = self.mapper.has_output();
                    self.fail(closed(started));
                }
                return;
            }
            ThreadNotification::Malformed { method } => {
                if matches!(self.state, State::Streaming) {
                    self.fail(ModelError::new(
                        ErrorKind::Protocol,
                        format!("Codex sent a {method} notification that didn't parse"),
                    ));
                }
                return;
            }
            // Another turn's events, the echoes, retried errors (C2 decides
            // what to do about them), usage fallbacks, reroutes and settled
            // requests carry nothing for this step.
            _ => return,
        };
        for event in events {
            if let Err(error) = self.map(&event) {
                self.fail(error);
                return;
            }
        }
        if self.mapper.is_complete() && matches!(self.state, State::Streaming) {
            match self.mapper.finish() {
                Ok(response) => {
                    self.state = State::Settling {
                        response: Box::new(response),
                        deadline: Instant::now() + SETTLE,
                    };
                    self.settle_if_ready();
                }
                Err(error) => self.fail(error),
            }
        }
    }

    fn map(&mut self, event: &Value) -> Result<()> {
        let events = self.mapper.on_event(event)?;
        self.events.extend(events);
        Ok(())
    }

    fn turn_completed(&mut self, status: TurnStatus, error: Option<TurnError>) {
        if matches!(self.state, State::Settling { .. }) {
            self.settle_now();
            return;
        }
        if !matches!(self.state, State::Streaming) {
            return;
        }
        let started = self.mapper.has_output();
        let failure = match (status, error) {
            (_, Some(error)) => turn_error(&error, started),
            (TurnStatus::Interrupted, None) => ModelError::transient(
                ErrorKind::UncertainResponse,
                "Codex interrupted the turn before its response completed",
                TransientCause::StreamTruncated,
            ),
            _ => ModelError::new(
                ErrorKind::Protocol,
                "Codex ended the turn before its response completed",
            ),
        };
        self.fail(failure);
    }

    /// Ends a complete step once every `quip` call has its handle, or, with
    /// no calls, once the turn completed.
    fn settle_if_ready(&mut self) {
        let State::Settling { response, .. } = &self.state else {
            return;
        };
        let calls = &self.adapter.calls;
        if !response.tool_calls.is_empty()
            && calls
                .iter()
                .all(|call| self.held.iter().any(|held| &held.call_id == call))
        {
            self.settle_now();
        }
    }

    fn settle_now(&mut self) {
        if let State::Settling { response, .. } = std::mem::replace(&mut self.state, State::Done) {
            self.finish(*response);
        }
    }
}

/// A thread that is not what Quip asked for (CP §4.2, §8.1), named by kind.
pub(crate) fn purity(what: &str) -> ModelError {
    ModelError {
        provider_code: Some(PURITY.into()),
        ..ModelError::new(
            ErrorKind::Refused,
            format!("Quip's Codex pipe found {what}, so it released the thread without using it"),
        )
    }
}

fn closed(started: bool) -> ModelError {
    ModelError::transient(
        if started {
            ErrorKind::UncertainResponse
        } else {
            ErrorKind::Transport
        },
        "Codex's daemon stopped sending the thread's events",
        if started {
            TransientCause::StreamReset
        } else {
            TransientCause::Connect
        },
    )
}

pub(crate) fn connection_lost(reason: CloseReason, started: bool) -> ModelError {
    ModelError {
        message: format!("the connection to Codex's daemon closed: {reason}"),
        ..closed(started)
    }
}

/// A turn's error. Milestone C2 maps `codexErrorInfo` onto EP's classes
/// (CP §11.1); until then the class is only reported as the code.
fn turn_error(error: &TurnError, started: bool) -> ModelError {
    let message: String = error
        .message
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(crate::external::http::MAX_ERROR_MESSAGE_CHARS)
        .collect();
    let message = if message.trim().is_empty() {
        "Codex reported an error for the turn".to_owned()
    } else {
        format!("Codex reported an error for the turn: {message}")
    };
    ModelError {
        provider_code: error
            .info
            .as_ref()
            .and_then(|info| crate::external::http::provider_code(&info.kind)),
        ..ModelError::new(
            if started {
                ErrorKind::UncertainResponse
            } else {
                ErrorKind::Backend
            },
            message,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AssistantPart, BlockKind, FinishReason, external::http::EndpointKey};
    use std::path::Path;

    fn mapper() -> EventMapper {
        EventMapper::new(
            "gpt-test",
            EndpointKey::codex_pipe(Path::new("/nonexistent-home"), "gw"),
            StreamLimits::default(),
        )
    }

    fn run(mapper: &mut EventMapper, events: Vec<Value>) -> Vec<ModelEvent> {
        let mut out = Vec::new();
        for event in events {
            out.extend(mapper.on_event(&event).unwrap());
        }
        out
    }

    #[test]
    fn deltas_and_raw_items_assemble_the_response_in_order() {
        let mut adapter = Adapter::default();
        let mut mapper = mapper();
        let mut events = Vec::new();
        let mut feed = |mapped: Vec<Value>, mapper: &mut EventMapper| {
            events.extend(run(mapper, mapped));
        };
        feed(adapter.summary_delta("rs_1", "Plan", 0), &mut mapper);
        feed(adapter.summary_delta("rs_1", "Second", 1), &mut mapper);
        feed(
            adapter.raw_item(&json!({
                "type": "reasoning", "id": "rs_1",
                "summary": [{"type": "summary_text", "text": "Plan"},
                            {"type": "summary_text", "text": "Second"}],
                "content": null, "encrypted_content": "gAAAA-sealed",
            })),
            &mut mapper,
        );
        feed(adapter.agent_delta("msg_1", "Let me"), &mut mapper);
        feed(adapter.agent_delta("msg_1", " check."), &mut mapper);
        feed(
            adapter.raw_item(&json!({
                "type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
                "phase": "commentary",
                "content": [{"type": "output_text", "text": "Let me check.", "annotations": []}],
            })),
            &mut mapper,
        );
        for (call, name) in [("call_1", "read"), ("call_2", "mcp-docs__search")] {
            feed(
                adapter.raw_item(&json!({
                    "type": "function_call", "id": format!("fc_{call}"), "status": "completed",
                    "name": name, "namespace": "quip", "arguments": "{\"n\":1}", "call_id": call,
                })),
                &mut mapper,
            );
        }
        // Codex's own records after an interrupt are not output.
        feed(
            adapter.raw_item(&json!({"type": "function_call_output", "call_id": "call_1",
                                      "output": "dynamic tool call was cancelled"})),
            &mut mapper,
        );
        feed(
            adapter.raw_item(&json!({"type": "message", "role": "user",
                                      "content": [{"type": "input_text", "text": "<turn_aborted>"}]})),
            &mut mapper,
        );
        let usage = TokenUsage {
            input_tokens: 1000,
            cached_input_tokens: 400,
            output_tokens: 20,
            ..TokenUsage::default()
        };
        feed(vec![Adapter::completed(Some(&usage))], &mut mapper);
        assert!(mapper.is_complete());
        let response = mapper.finish().unwrap();
        assert_eq!(adapter.calls, ["call_1", "call_2"]);
        assert_eq!(response.finish_reason, FinishReason::ToolCalls);
        assert_eq!(response.text, "Let me check.");
        assert_eq!(response.thinking, "Plan\n\nSecond");
        let names: Vec<_> = response
            .tool_calls
            .iter()
            .map(|call| call.name.as_str())
            .collect();
        assert_eq!(names, ["read", "mcp__docs__search"]);
        assert_eq!(response.usage.input, 600);
        assert_eq!(response.usage.cache_read, 400);
        assert_eq!(response.usage.output, 20);
        assert!(
            matches!(&response.parts[0], AssistantPart::Thinking { seal: Some(seal), .. }
                if seal.payload == "gAAAA-sealed" && seal.item_id.as_deref() == Some("rs_1"))
        );
        assert!(
            matches!(&response.parts[1], AssistantPart::Text { item: Some(tag), .. }
                if tag.phase.as_deref() == Some("commentary"))
        );
        assert_eq!(response.parts.len(), 4);
        // The streamed events: one block per item, each call's arguments as
        // a fragment.
        let boundaries: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                ModelEvent::Boundary(kind) => Some(*kind),
                _ => None,
            })
            .collect();
        assert_eq!(
            boundaries,
            [
                BlockKind::Thinking,
                BlockKind::Text,
                BlockKind::ToolCall,
                BlockKind::ToolCall
            ]
        );
        assert!(events.contains(&ModelEvent::ToolCallFragment {
            index: 1,
            id: None,
            name: None,
            arguments: "{\"n\":1}".into(),
        }));
    }

    #[test]
    fn a_raw_item_without_its_deltas_id_takes_the_oldest_open_item() {
        let mut adapter = Adapter::default();
        let mut mapper = mapper();
        let mut events = adapter.agent_delta("delta-id", "Hello");
        events.extend(adapter.raw_item(&json!({
            "type": "message", "id": "msg_other", "role": "assistant",
            "content": [{"type": "output_text", "text": "Hello"}],
        })));
        events.push(Adapter::completed(None));
        run(&mut mapper, events);
        let response = mapper.finish().unwrap();
        assert_eq!(response.text, "Hello", "the text isn't doubled");
        assert_eq!(response.parts.len(), 1);
    }

    #[test]
    fn a_message_without_deltas_takes_its_text_from_the_raw_item() {
        let mut adapter = Adapter::default();
        let mut mapper = mapper();
        let mut events = adapter.reasoning_delta("rs_1", "raw thought");
        events.extend(adapter.raw_item(&json!({
            "type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": "Done."}],
        })));
        events.push(Adapter::completed(None));
        let streamed = run(&mut mapper, events);
        assert!(streamed.contains(&ModelEvent::Text("Done.".into())));
        let response = mapper.finish().unwrap();
        assert_eq!(response.thinking, "raw thought");
        assert_eq!(response.text, "Done.");
        assert_eq!(response.finish_reason, FinishReason::Stop);
    }

    #[test]
    fn calls_outside_the_quip_namespace_are_unknown_tools() {
        let mut adapter = Adapter::default();
        let mut mapper = mapper();
        let mut events = adapter.raw_item(&json!({
            "type": "function_call", "name": "shell", "arguments": "{}", "call_id": "call_x",
        }));
        events.extend(adapter.raw_item(&json!({
            "type": "function_call", "name": "exec", "namespace": "functions",
            "arguments": "{}", "call_id": "call_y",
        })));
        events.push(Adapter::completed(None));
        run(&mut mapper, events);
        let response = mapper.finish().unwrap();
        assert_eq!(adapter.foreign, 2);
        assert!(adapter.calls.is_empty());
        let names: Vec<_> = response
            .tool_calls
            .iter()
            .map(|call| call.name.as_str())
            .collect();
        assert_eq!(names, ["codex_none__shell", "codex_functions__exec"]);
        assert_eq!(
            foreign_name(Some("a.b"), "c").len(),
            18,
            "hashed when invalid"
        );
    }

    #[test]
    fn a_tool_item_quip_never_declared_fails_the_stream() {
        let mut adapter = Adapter::default();
        let mut mapper = mapper();
        let events = adapter.raw_item(&json!({"type": "local_shell_call", "call_id": "x"}));
        let error = mapper.on_event(&events[0]).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Protocol);
    }

    #[test]
    fn turn_errors_keep_the_class_as_the_code_and_cut_the_message() {
        let error = turn_error(
            &TurnError {
                message: format!("limit\nreached {}", "x".repeat(900)),
                info: Some(quip_codex_pipe::ErrorInfo {
                    kind: "usageLimitExceeded".into(),
                    http_status_code: Some(429),
                }),
            },
            false,
        );
        assert_eq!(error.kind, ErrorKind::Backend);
        assert_eq!(error.provider_code.as_deref(), Some("usageLimitExceeded"));
        assert!(!error.message.contains('\n'));
        assert!(
            error.message.chars().count() < 600,
            "{}",
            error.message.len()
        );
        assert!(!error.is_transient());
        let purity = purity("the thread's sandbox");
        assert_eq!(purity.kind, ErrorKind::Refused);
        assert_eq!(purity.provider_code.as_deref(), Some(PURITY));
    }
}
