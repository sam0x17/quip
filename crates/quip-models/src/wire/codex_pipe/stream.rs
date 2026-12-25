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
//! Items Codex records itself, such as a call's output or the
//! `<turn_aborted>` marker, are not model output and are skipped: those the
//! step expects, Codex's copies of the outputs and queued messages it sent
//! on a held thread, are checked off, and any other makes the thread unfit
//! to keep. Items whose turn id starts with `auto-compact-` are the
//! pre-flight echoes of what Quip injected, which the provider audited
//! before `turn/start` (CP §12.1); they are counted and skipped. Codex's
//! records of a held thread's answered outputs are checked after the fact:
//! one with other content than Quip sent fails the step as impure.
//!
//! **Tool calls.** The calls come from the raw `function_call` items. Each
//! `item/tool/call` request that follows is only the handle Codex waits on
//! for the answer: the step holds it and never answers it (CP §7). Once the
//! response is complete the step waits, at most [`SETTLE`], for a handle per
//! call to a tool Quip declared, or for `turn/completed` when there are no
//! calls, then ends. A session step parks the thread for the chat's next
//! step, which answers the held calls (CP §5), when the thread holds exactly
//! what Quip would send a fresh one: no request Codex made on its own, no
//! record Quip didn't expect, and Codex's output items, of every type, equal,
//! as the model sees them, to Quip's replay of the response. Otherwise, and in per-step
//! mode, the thread is released: its open turn is interrupted, which makes
//! Codex settle the held calls itself without sampling again, and the
//! thread is unsubscribed. A call outside the `quip` namespace means
//! the purity controls failed; it reaches Quip's loop as an unknown tool and
//! is counted ([`CodexPipeStream::foreign_calls`]). A `quip` call to a tool
//! Quip never declared reaches the loop under its own name, which the loop
//! answers as an unknown tool, and is counted too
//! ([`CodexPipeStream::undeclared_calls`]). Codex sends no handle for either
//! kind: it answers them itself and samples again unless another call is
//! held, so a response whose calls are all of these kinds ends the step at
//! once.
//!
//! **Requests Quip didn't ask for.** Codex samples again within the turn
//! without asking Quip when a response ends with `end_turn: false` or is
//! cut off, or after answering a call itself. Any sign of that on the step's
//! turn once the response is complete, such as a delta, an output item that
//! isn't one of Codex's records, another `rawResponse/completed`, an error
//! or a handle for a call the response didn't make, ends the step at once
//! with the first response, and is recorded
//! ([`CodexPipeStream::sampled_again`]).
//!
//! **Watchdog.** After `turn/start`, or after the last answer, the first
//! event must arrive within the step's idle budget, and so must each next
//! one, as on the direct path (CP §8.2); otherwise the step fails and the
//! thread is released.

use super::{
    errors,
    pipe::{Busy, StepGuard},
    project,
    provider::CodexPipeProvider,
    replay,
    session::{Controls, EchoKey, LiveThread, Session, TurnState, echo_key, model_view},
};
use crate::{
    AssistantResponse, ErrorKind, ModelError, ModelEvent, PartialResponse, Result, StreamLimits,
    TransientCause,
    external::http::EndpointKey,
    wire::{ids::wire_tool_name, responses::sse::EventMapper},
};
use quip_codex_pipe::{
    CloseReason, RequestId, ThreadEvent, ThreadId, ThreadNotification, TokenUsage,
    ToolCall as HandleCall, TurnError, TurnId, TurnStatus,
    tools::{NAMESPACE, decode_name},
};
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt,
    time::Duration,
};
use tokio::time::Instant;

/// How long a complete response waits for its calls' handles, or for
/// `turn/completed` when it has none, before the step ends anyway.
pub const SETTLE: Duration = Duration::from_secs(2);

/// How the turn ids Codex gives the pre-flight echoes of the thread's
/// initial context and of injected items start: Codex numbers them per
/// thread, `auto-compact-0` for the first `thread/inject_items` and one more
/// for each later one (`core/src/session/mod.rs`, `next_internal_sub_id`).
pub const ECHO_TURN_PREFIX: &str = "auto-compact-";

/// Whether `turn_id` is a pre-flight echo's rather than a model turn's.
pub fn is_echo_turn(turn_id: &TurnId) -> bool {
    turn_id.as_str().starts_with(ECHO_TURN_PREFIX)
}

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
#[derive(Debug)]
pub(crate) struct Adapter {
    next_index: u64,
    /// Output items by Codex's item id.
    by_id: HashMap<String, (u64, Kind)>,
    /// Items started by deltas whose raw item hasn't arrived, oldest first.
    open: VecDeque<(u64, Kind)>,
    /// The names of the tools Quip declared for the step.
    declared: HashSet<String>,
    /// The call ids of the response's `quip` calls to declared tools, in
    /// order: the calls whose handles the step waits for.
    calls: Vec<String>,
    foreign: usize,
    undeclared: usize,
    /// The model's output items exactly as Codex reported them, in order:
    /// every item that isn't one of Codex's records, of whatever type.
    outputs: Vec<Value>,
    /// On the degrade path (CP §12.4), what each item's deltas said, for
    /// the items Quip builds in place of the raw ones: by output index, the
    /// item id, the text and the summary parts.
    said: HashMap<u64, (String, String, Vec<String>)>,
}

impl Adapter {
    /// An adapter for a step whose request declared the tools `declared`.
    pub(crate) fn new(declared: impl IntoIterator<Item = String>) -> Self {
        Self {
            next_index: 0,
            by_id: HashMap::new(),
            open: VecDeque::new(),
            declared: declared.into_iter().collect(),
            calls: Vec::new(),
            foreign: 0,
            undeclared: 0,
            outputs: Vec::new(),
            said: HashMap::new(),
        }
    }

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

    /// Notes what a delta said, for the degrade path.
    fn note(
        &mut self,
        index: u64,
        item_id: &str,
        text: Option<&str>,
        summary: Option<(usize, &str)>,
    ) {
        let said = self
            .said
            .entry(index)
            .or_insert_with(|| (item_id.to_owned(), String::new(), Vec::new()));
        if let Some(text) = text {
            said.1.push_str(text);
        }
        if let Some((part, text)) = summary {
            if said.2.len() <= part {
                said.2.resize(part + 1, String::new());
            }
            said.2[part].push_str(text);
        }
    }

    pub(crate) fn agent_delta(&mut self, item_id: &str, delta: &str) -> Vec<Value> {
        let mut events = Vec::new();
        let index = self.delta_item(item_id, Kind::Message, &mut events);
        self.note(index, item_id, Some(delta), None);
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
        let part = usize::try_from(summary.max(0)).unwrap_or(0).min(64);
        self.note(index, item_id, None, Some((part, delta)));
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
        // An item of a type Quip doesn't replay stays in Codex's copy of the
        // thread all the same, so it goes in too: the thread then holds
        // something Quip's replay lacks, and isn't kept (CP §5.2).
        if !is_codex_record(item) {
            self.outputs.push(item.clone());
        }
        match kind {
            "message" if object.get("role").and_then(Value::as_str) == Some("assistant") => {
                self.done(object, Kind::Message)
            }
            "reasoning" => self.done(object, Kind::Reasoning),
            "function_call" => self.call(object),
            _ if is_codex_record(item) => Vec::new(),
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
            let name = decode_name(name).into_owned();
            if !self.declared.contains(&name) {
                self.undeclared += 1;
            } else if let Some(call_id) = item.get("call_id").and_then(Value::as_str) {
                self.calls.push(call_id.to_owned());
            }
            name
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

    /// On the degrade path, the items the deltas started, built from what
    /// they said, in place of the raw items Codex doesn't send (CP §12.4).
    /// A message goes in the model's outputs, for the parking check;
    /// reasoning doesn't, since without its encrypted content Quip doesn't
    /// replay it and Codex keeps its own copy on the thread.
    pub(crate) fn close_open(&mut self) -> Vec<Value> {
        let open: Vec<(u64, Kind)> = self.open.iter().copied().collect();
        let mut events = Vec::new();
        for (index, kind) in open {
            let (id, text, summary) = self.said.remove(&index).unwrap_or_default();
            let item = match kind {
                Kind::Message => {
                    let item = json!({"type": "message", "id": id, "role": "assistant",
                                      "content": [{"type": "output_text", "text": text}]});
                    self.outputs.push(item.clone());
                    item
                }
                Kind::Reasoning => json!({"type": "reasoning", "id": id,
                    "summary": summary.iter()
                        .map(|text| json!({"type": "summary_text", "text": text}))
                        .collect::<Vec<_>>()}),
            };
            if let Value::Object(item) = &item {
                events.extend(self.done(item, kind));
            }
        }
        events
    }

    /// On the degrade path, the call an `item/tool/call` request carries,
    /// as the raw `function_call` item Codex doesn't send, after the items
    /// the deltas started, which ended before it.
    pub(crate) fn handle_call(&mut self, call: &HandleCall) -> Result<Vec<Value>> {
        if call.namespace.as_deref() == Some(NAMESPACE) {
            crate::secret_use::require_original(&decode_name(&call.tool))?;
        }
        let mut item = json!({"type": "function_call", "call_id": call.call_id,
                              "name": call.tool, "arguments": call.arguments.to_string()});
        if let Some(namespace) = &call.namespace {
            item["namespace"] = json!(namespace);
        }
        let mut events = self.close_open();
        events.extend(self.raw_item(&item));
        Ok(events)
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

/// Whether a raw item is one of Codex's own records in the thread rather
/// than model output: a user or developer message (such as `<turn_aborted>`)
/// or a call's output, which Codex records for a call it cancelled or
/// answered itself.
fn is_codex_record(item: &Value) -> bool {
    match item.get("type").and_then(Value::as_str) {
        Some("function_call_output") => true,
        Some("message") => item.get("role").and_then(Value::as_str) != Some("assistant"),
        _ => false,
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

/// How a step used a thread (CP §5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadUse {
    /// A fresh thread, released when the step ends (CP §5.5).
    PerStep,
    /// A fresh session thread: the chat had none.
    Fresh,
    /// A fresh session thread in place of the chat's, released for this
    /// reason.
    Replaced(&'static str),
    /// The chat's session thread, continued.
    Continued,
}

/// What happens to the thread when the step ends.
pub(crate) enum Ending {
    /// Released: a per-step thread.
    Release,
    /// Parked for the chat's next step, when it can be kept.
    Park(Box<Park>),
}

/// What parking a session thread needs.
pub(crate) struct Park {
    /// The chat's key.
    pub(crate) busy: Busy,
    /// The provider, to project the response as Quip will replay it.
    pub(crate) provider: CodexPipeProvider,
    pub(crate) controls: Controls,
    pub(crate) epoch: u64,
    /// The step's projected history: what the thread holds before the
    /// response.
    pub(crate) history: Vec<Value>,
}

/// What a step that replayed seals needs to retry once without them (CP
/// §6.3).
pub(crate) struct StripRetry {
    pub(crate) provider: CodexPipeProvider,
    pub(crate) request: crate::CompletionRequest,
    /// The `seal_key` of each seal the step replayed, retired on the retry.
    pub(crate) seals: Vec<u64>,
}

/// What a step's stream starts from.
pub(crate) struct StepSetup {
    pub(crate) thread: LiveThread,
    /// The pipe's endpoint key and the model, for the replay records.
    pub(crate) endpoint: EndpointKey,
    pub(crate) model: String,
    pub(crate) turn_id: TurnId,
    pub(crate) mapper: EventMapper,
    pub(crate) limits: StreamLimits,
    /// Events read before the stream started, handled first.
    pub(crate) queued: VecDeque<ThreadEvent>,
    pub(crate) echoes: usize,
    pub(crate) declared: Vec<String>,
    /// Items Quip sent whose copies Codex records on the step's turn: the
    /// outputs and queued messages of a held thread's answers.
    pub(crate) expected: Vec<Value>,
    /// The watchdog's budget for the first event and between events.
    pub(crate) idle: Duration,
    pub(crate) ending: Ending,
    pub(crate) step: StepGuard,
    pub(crate) used: ThreadUse,
    pub(crate) retry: Option<Box<StripRetry>>,
    /// Codex sends no raw events: the degrade path (CP §12.4).
    pub(crate) degraded: bool,
    /// Report the pipe's queued notices as the stream's first events.
    pub(crate) notices: bool,
}

/// One pipe step. Partial output stays readable after a failure; only
/// [`Self::result`] is executable.
///
/// Ending it parks its thread for the chat's next step, when it is a
/// session step whose thread can be kept, or releases it. Dropping it, or a
/// failure, releases it: the open turn is interrupted and the thread
/// unsubscribed, so held calls are never answered and Codex settles them
/// without sampling again.
pub struct CodexPipeStream {
    thread: Option<LiveThread>,
    endpoint: EndpointKey,
    model: String,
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
    sampled_again: bool,
    codex_retried: bool,
    audit_failed: bool,
    expected: Vec<EchoKey>,
    unexpected: usize,
    turn_status: Option<TurnStatus>,
    thread_closed: bool,
    idle: Duration,
    ending: Ending,
    used: ThreadUse,
    parked: bool,
    retry: Option<Box<StripRetry>>,
    /// The step failed with a bad request about its seals: the next read
    /// retries it without them.
    restart: bool,
    seals_stripped: bool,
    degraded: bool,
    _step: StepGuard,
}

impl fmt::Debug for CodexPipeStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodexPipeStream")
            .field("thread", &self.thread_id)
            .field("turn", &self.turn_id)
            .field("used", &self.used)
            .field("complete", &self.result.is_some())
            .field("failed", &self.failure.is_some())
            .field("held", &self.held.len())
            .finish()
    }
}

impl CodexPipeStream {
    pub(crate) fn new(setup: StepSetup) -> Self {
        let StepSetup {
            thread,
            endpoint,
            model,
            turn_id,
            mapper,
            limits,
            queued,
            echoes,
            declared,
            expected,
            idle,
            ending,
            step,
            used,
            retry,
            degraded,
            notices,
        } = setup;
        // The pipe's notices go out first, once, as the step's own events.
        let events = if notices {
            step.take_notices()
                .into_iter()
                .map(|notice| ModelEvent::Notice(notice.to_string()))
                .collect()
        } else {
            VecDeque::new()
        };
        Self {
            thread_id: thread.thread_id().clone(),
            thread: Some(thread),
            endpoint,
            model,
            turn_id,
            adapter: Adapter::new(declared),
            mapper,
            limits,
            events,
            queued,
            state: State::Streaming,
            result: None,
            failure: None,
            error_reported: false,
            event_count: 0,
            held: Vec::new(),
            echoes,
            sampled_again: false,
            codex_retried: false,
            audit_failed: false,
            expected: expected.iter().map(echo_key).collect(),
            unexpected: 0,
            turn_status: None,
            thread_closed: false,
            idle,
            ending,
            used,
            parked: false,
            retry,
            restart: false,
            seals_stripped: false,
            degraded,
            _step: step,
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

    /// How the step used a thread.
    pub fn thread_use(&self) -> ThreadUse {
        self.used
    }

    /// Whether the step ended by parking its thread for the chat's next
    /// step.
    pub fn parked(&self) -> bool {
        self.parked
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

    /// How many `quip` calls named a tool Quip didn't declare. Codex answers
    /// those itself, and samples again unless another call is held.
    pub fn undeclared_calls(&self) -> usize {
        self.adapter.undeclared
    }

    /// Whether Codex was seen starting another model request on the step's
    /// turn after the response completed: a request Quip didn't ask for,
    /// whose output it discarded (CP §12.1's request-count invariant). The
    /// step stops listening at the first sign, so this is only whether one
    /// was seen.
    pub fn sampled_again(&self) -> bool {
        self.sampled_again
    }

    /// Whether the step ran on the degrade path, without raw events (CP
    /// §12.4).
    pub fn degraded(&self) -> bool {
        self.degraded
    }

    /// Whether the step failed at an error Codex said it would retry (CP
    /// §11.2): the turn was interrupted instead.
    pub fn codex_retried(&self) -> bool {
        self.codex_retried
    }

    /// Whether Codex's record of something the step sent on a held thread
    /// differed from it (CP §12.1's after-the-fact audit).
    pub fn audit_failed(&self) -> bool {
        self.audit_failed
    }

    /// How many pre-flight echoes arrived (CP §12.1).
    pub fn echoes(&self) -> usize {
        self.echoes
    }

    /// How many items Codex recorded on the step's turn that the step
    /// didn't send, such as an output for a call Codex answered itself.
    pub fn unexpected_records(&self) -> usize {
        self.unexpected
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

    /// Whether the step is the retry, on a fresh thread with every seal
    /// stripped, of a step Codex's backend refused as a bad request about
    /// its replayed reasoning (CP §6.3). The retry isn't a model-retry
    /// attempt; the chat records a seal epoch.
    pub fn seals_stripped(&self) -> bool {
        self.seals_stripped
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
    /// thread: its turn is interrupted (CP §8.3).
    pub fn cancel(&mut self) {
        if self.result.is_none() && self.failure.is_none() {
            self.fail(ModelError::new(
                ErrorKind::Cancelled,
                "model request cancelled",
            ));
        }
    }

    fn fail(&mut self, error: ModelError) {
        // Codex refused its own login: the kept answer may be stale (CP
        // §3.1).
        if error.provider_code.as_deref() == Some(errors::LOGIN) {
            self._step.forget_account();
        }
        // Dropping the thread releases it; dropping the ending frees the
        // chat's key.
        self.thread = None;
        self.ending = Ending::Release;
        self.queued.clear();
        self.events.clear();
        self.state = State::Done;
        self.failure = Some(error);
    }

    /// Ends the step with `response`: parks the thread when the step is a
    /// session step and the thread can be kept, else releases it. Only the
    /// handles of the response's own calls stay held.
    fn finish(&mut self, mut response: AssistantResponse) {
        replay::attach(
            &mut response.parts,
            &self.adapter.outputs,
            &self.endpoint,
            &self.model,
        );
        self.queued.clear();
        self.state = State::Done;
        let calls = &self.adapter.calls;
        self.held.retain(|held| calls.contains(&held.call_id));
        let thread = self.thread.take();
        let ending = std::mem::replace(&mut self.ending, Ending::Release);
        if let (Some(mut thread), Ending::Park(park)) = (thread, ending)
            && let Some((replay, turn)) = self.keepable(&response, &park)
        {
            let Park {
                busy,
                controls,
                epoch,
                history,
                ..
            } = *park;
            if busy.current(epoch) {
                if turn == TurnState::Idle {
                    thread.set_turn(None);
                }
                busy.park(Session {
                    thread,
                    epoch,
                    controls,
                    mirror: [history, replay].concat(),
                    turn,
                    last_used: Instant::now(),
                });
                self.parked = true;
            }
        }
        self.result = Some(response);
    }

    /// Whether the thread holds exactly what a fresh one would be sent for
    /// the history plus `response`, and in what state its turn is: the
    /// response as Quip replays it, and the turn. `None` when it doesn't,
    /// or when the turn is in no state to continue.
    fn keepable(
        &self,
        response: &AssistantResponse,
        park: &Park,
    ) -> Option<(Vec<Value>, TurnState)> {
        if self.sampled_again
            || self.adapter.foreign > 0
            || self.adapter.undeclared > 0
            || self.unexpected > 0
            || self.mapper.unknown_events() > 0
            || self.thread_closed
        {
            return None;
        }
        let replay = project::project_response(&response.parts, &park.provider.plan()).ok()?;
        let held: Vec<Value> = self.adapter.outputs.iter().map(model_view).collect();
        let sent: Vec<Value> = replay.iter().map(model_view).collect();
        if held != sent {
            return None;
        }
        let turn = if response.tool_calls.is_empty() {
            if self.turn_status != Some(TurnStatus::Completed) {
                return None;
            }
            TurnState::Idle
        } else {
            let calls = response
                .tool_calls
                .iter()
                .map(|call| {
                    self.held
                        .iter()
                        .find(|held| held.call_id == call.id)
                        .cloned()
                })
                .collect::<Option<Vec<_>>>()?;
            TurnState::Held {
                turn_id: self.turn_id.clone(),
                calls,
            }
        };
        Some((replay, turn))
    }

    pub async fn next_event(&mut self) -> Result<Option<ModelEvent>> {
        loop {
            if std::mem::take(&mut self.restart)
                && let Some(retry) = self.retry.take()
            {
                let StripRetry {
                    provider,
                    request,
                    seals,
                } = *retry;
                if let Some(memory) = &provider.settings().seals {
                    memory.retire(&seals);
                }
                match provider.stream_with(request, true, &mut |_| {}).await {
                    Ok(mut next) => {
                        next.seals_stripped = true;
                        *self = next;
                    }
                    Err(error) => {
                        self.failure = Some(error);
                        self.error_reported = false;
                    }
                }
                continue;
            }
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
                    let Some(thread) = self.thread.as_mut() else {
                        self.fail(closed(false));
                        continue;
                    };
                    let deadline = match &self.state {
                        State::Settling { deadline, .. } => *deadline,
                        _ => Instant::now() + self.idle,
                    };
                    match tokio::time::timeout_at(deadline, thread.route().recv()).await {
                        Ok(event) => event,
                        Err(_) if matches!(self.state, State::Settling { .. }) => {
                            self.settle_now();
                            continue;
                        }
                        Err(_) => {
                            let started = self.mapper.has_output();
                            self.fail(idle_timeout(self.idle, started));
                            continue;
                        }
                    }
                }
            };
            match event {
                Some(event) => self.handle(event),
                None => {
                    if matches!(self.state, State::Settling { .. }) {
                        self.thread_closed = true;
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
                    self.thread_closed = true;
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
        if call.turn_id != self.turn_id {
            return;
        }
        if matches!(self.state, State::Settling { .. })
            && !self.adapter.calls.contains(&call.call_id)
        {
            // A call the complete response didn't make: another response's.
            self.extra_request();
            return;
        }
        if self.held.iter().any(|held| held.call_id == call.call_id) {
            return;
        }
        if self.degraded && matches!(self.state, State::Streaming) {
            let events = match self.adapter.handle_call(&call) {
                Ok(events) => events,
                Err(error) => return self.fail(error),
            };
            for event in events {
                if let Err(error) = self.map(&event) {
                    self.fail(error);
                    return;
                }
            }
        }
        self.held.push(HeldCall {
            call_id: call.call_id,
            request_id: call.request_id,
            turn_id: call.turn_id,
        });
        self.settle_if_ready();
    }

    /// Whether a notification for `turn_id` is the step's; an echo is
    /// counted instead.
    fn ours(&mut self, turn_id: &TurnId) -> bool {
        if is_echo_turn(turn_id) {
            self.echoes += 1;
            return false;
        }
        *turn_id == self.turn_id
    }

    /// One of Codex's own records on the step's turn: checked off when the
    /// step expects it, else counted. A record of a tool result the step
    /// sent, but with other content, is the after-the-fact audit of
    /// answered calls failing (CP §12.1): the request already went out with
    /// it, so the step fails as impure.
    fn record(&mut self, item: &Value) {
        let key = echo_key(item);
        match self.expected.iter().position(|expected| *expected == key) {
            Some(index) => {
                self.expected.remove(index);
            }
            None if key.call_id().is_some()
                && self
                    .expected
                    .iter()
                    .any(|expected| expected.call_id() == key.call_id()) =>
            {
                self.audit_failed = true;
                self.fail(purity("a tool result Codex changed"));
            }
            None => self.unexpected += 1,
        }
    }

    /// The turn ended: nothing is left to interrupt.
    fn turn_ended(&mut self, status: TurnStatus) {
        self.turn_status = Some(status);
        if let Some(thread) = self.thread.as_mut() {
            thread.turn_ended();
        }
    }

    fn notification(&mut self, note: ThreadNotification) {
        if matches!(self.state, State::Settling { .. }) {
            self.settling(note);
            return;
        }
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
                if is_codex_record(&item) {
                    self.record(&item);
                    return;
                }
                self.adapter.raw_item(&item)
            }
            ThreadNotification::RawResponseCompleted { turn_id, usage, .. }
                if self.ours(&turn_id) =>
            {
                vec![Adapter::completed(usage.as_ref())]
            }
            // Without raw events, the response's usage marks its end.
            ThreadNotification::TokenUsage { turn_id, last, .. }
                if self.degraded && self.ours(&turn_id) =>
            {
                let mut events = self.adapter.close_open();
                events.push(Adapter::completed(Some(&last)));
                events
            }
            ThreadNotification::TurnCompleted {
                turn_id,
                status,
                error,
            } if turn_id == self.turn_id => {
                self.turn_ended(status);
                self.turn_completed(status, error);
                return;
            }
            ThreadNotification::Error {
                turn_id,
                error,
                will_retry,
            } if turn_id == self.turn_id => {
                // At Codex's first visible retry the step fails as
                // transient, which interrupts the turn, and Quip's
                // model-retry starts a fresh thread (CP §11.2, §25 D3).
                let started = self.mapper.has_output();
                let failure = if will_retry {
                    self.codex_retried = true;
                    errors::retried_error(&error, started)
                } else {
                    self.restart = self.strips(&error, started);
                    turn_error(&error, started)
                };
                self.fail(failure);
                return;
            }
            ThreadNotification::McpServerStartup { .. } => {
                self.fail(purity("an MCP server started for the thread"));
                return;
            }
            ThreadNotification::ThreadClosed => {
                let started = self.mapper.has_output();
                self.fail(closed(started));
                return;
            }
            ThreadNotification::Malformed { method } => {
                self.fail(ModelError::new(
                    ErrorKind::Protocol,
                    format!("Codex sent a {method} notification that didn't parse"),
                ));
                return;
            }
            // Another turn's events, the echoes, usage fallbacks, reroutes
            // and settled requests carry nothing for this step.
            _ => return,
        };
        for event in events {
            if let Err(error) = self.map(&event) {
                self.fail(error);
                return;
            }
        }
        if self.mapper.is_complete() {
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

    /// A notification once the response is complete. The turn's end or the
    /// thread's end settles the step; any sign that Codex sampled again on
    /// the turn settles it too, and is recorded. An error for the turn is
    /// such a sign, since only a request can fail or be retried once the
    /// response is complete.
    fn settling(&mut self, note: ThreadNotification) {
        let again = match note {
            ThreadNotification::AgentMessageDelta { turn_id, .. }
            | ThreadNotification::ReasoningSummaryDelta { turn_id, .. }
            | ThreadNotification::ReasoningTextDelta { turn_id, .. }
            | ThreadNotification::RawResponseCompleted { turn_id, .. }
            | ThreadNotification::Error { turn_id, .. } => self.ours(&turn_id),
            ThreadNotification::RawItemCompleted { turn_id, item } => {
                if !self.ours(&turn_id) {
                    false
                } else if is_codex_record(&item) {
                    self.record(&item);
                    false
                } else {
                    true
                }
            }
            ThreadNotification::TurnCompleted {
                turn_id, status, ..
            } if turn_id == self.turn_id => {
                self.turn_ended(status);
                self.settle_now();
                return;
            }
            ThreadNotification::ThreadClosed => {
                self.thread_closed = true;
                self.settle_now();
                return;
            }
            _ => false,
        };
        if again {
            self.extra_request();
        }
    }

    /// Records that Codex sampled again on the turn, and ends the step with
    /// the complete response.
    fn extra_request(&mut self) {
        self.sampled_again = true;
        self.settle_now();
    }

    fn map(&mut self, event: &Value) -> Result<()> {
        let events = self.mapper.on_event(event)?;
        self.events.extend(events);
        Ok(())
    }

    /// Whether a failure with `error` is retried without seals: a bad
    /// request about them, before any output, on a step that replayed
    /// some.
    fn strips(&self, error: &TurnError, started: bool) -> bool {
        !started && self.retry.is_some() && errors::rejects_seals(error)
    }

    fn turn_completed(&mut self, status: TurnStatus, error: Option<TurnError>) {
        let started = self.mapper.has_output();
        let failure = match (status, error) {
            (_, Some(error)) => {
                self.restart = self.strips(&error, started);
                turn_error(&error, started)
            }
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

    /// Ends a complete step once every call to a declared tool has its
    /// handle: at once when the response's calls are all foreign or
    /// undeclared. Without calls, the turn's end settles it.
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

pub(crate) fn closed(started: bool) -> ModelError {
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

/// The step's watchdog fired: no event for the step within `idle` (CP
/// §8.2), as the direct path's idle timeout.
fn idle_timeout(idle: Duration, started: bool) -> ModelError {
    ModelError::transient(
        if started {
            ErrorKind::UncertainResponse
        } else {
            ErrorKind::Transport
        },
        format!(
            "Codex's daemon sent nothing for the step within {}s",
            idle.as_secs()
        ),
        TransientCause::Timeout,
    )
}

pub(crate) fn connection_lost(reason: CloseReason, started: bool) -> ModelError {
    ModelError {
        message: format!("the connection to Codex's daemon closed: {reason}"),
        ..closed(started)
    }
}

/// A turn's error as EP's class (CP §11.1, [`errors::turn_error`]).
fn turn_error(error: &TurnError, started: bool) -> ModelError {
    errors::turn_error(error, started)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AssistantPart, BlockKind, FinishReason,
        external::http::{EndpointKey, MAX_ERROR_MESSAGE_CHARS},
    };
    use std::path::Path;

    fn mapper() -> EventMapper {
        EventMapper::new(
            "gpt-test",
            EndpointKey::codex_pipe(Path::new("/nonexistent-home"), "gw"),
            StreamLimits::default(),
        )
    }

    fn adapter(declared: &[&str]) -> Adapter {
        Adapter::new(declared.iter().map(|name| (*name).to_owned()))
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
        let mut adapter = adapter(&["read", "mcp__docs__search"]);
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
    fn secret_arguments_cannot_be_reconstructed_from_a_degraded_handle() {
        let mut adapter = adapter(&["secret_request"]);
        let call = HandleCall {
            request_id: RequestId::Integer(0),
            turn_id: TurnId::new("turn-1"),
            call_id: "call_1".into(),
            namespace: Some(NAMESPACE.into()),
            tool: "secret_request".into(),
            arguments: serde_json::from_str(crate::secret_use::EXAMPLE).unwrap(),
        };
        assert_eq!(
            adapter.handle_call(&call).unwrap_err().kind,
            ErrorKind::Protocol
        );
        assert!(adapter.calls.is_empty());
        assert!(adapter.outputs.is_empty());
    }

    /// Without raw events, the deltas and the `item/tool/call` requests
    /// build the response: the reasoning, without a seal, isn't replayed,
    /// the message closes before the call that follows it, and the outputs
    /// Quip keeps for the parking check are the message and the call.
    #[test]
    fn the_degrade_path_builds_items_from_the_deltas_and_the_call_requests() {
        let mut adapter = adapter(&["read"]);
        let mut mapper = mapper();
        let mut events = adapter.summary_delta("rs_1", "Look", 0);
        events.extend(adapter.summary_delta("rs_1", " it up.", 0));
        events.extend(adapter.agent_delta("msg_1", "Let me"));
        events.extend(adapter.agent_delta("msg_1", " check."));
        events.extend(
            adapter
                .handle_call(&HandleCall {
                    request_id: RequestId::Integer(0),
                    turn_id: TurnId::new("turn-1"),
                    call_id: "call_1".into(),
                    namespace: Some(NAMESPACE.into()),
                    tool: "read".into(),
                    arguments: json!({"n": 1}),
                })
                .unwrap(),
        );
        events.extend(adapter.close_open());
        events.push(Adapter::completed(Some(&TokenUsage {
            input_tokens: 10,
            output_tokens: 2,
            ..TokenUsage::default()
        })));
        run(&mut mapper, events);
        assert!(mapper.is_complete());
        let response = mapper.finish().unwrap();
        assert_eq!(response.finish_reason, FinishReason::ToolCalls);
        assert_eq!(response.thinking, "Look it up.");
        assert_eq!(response.text, "Let me check.");
        assert!(matches!(
            &response.parts[0],
            AssistantPart::Thinking { seal: None, .. }
        ));
        assert!(matches!(&response.parts[1], AssistantPart::Text { .. }));
        assert_eq!(response.tool_calls[0].name, "read");
        assert_eq!(response.tool_calls[0].arguments, json!({"n": 1}));
        assert_eq!(adapter.calls, ["call_1"]);
        let kinds: Vec<&str> = adapter
            .outputs
            .iter()
            .filter_map(|item| item["type"].as_str())
            .collect();
        assert_eq!(kinds, ["message", "function_call"]);
        assert_eq!(adapter.outputs[0]["content"][0]["text"], "Let me check.");
    }

    #[test]
    fn a_raw_item_without_its_deltas_id_takes_the_oldest_open_item() {
        let mut adapter = adapter(&["read"]);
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
        let mut adapter = adapter(&["read"]);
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
        let mut adapter = adapter(&["read"]);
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

    /// Codex answers a `quip` call to a tool Quip never declared itself and
    /// sends no handle for it, so the step doesn't wait for one. The loop
    /// gets the call under its own name and answers it as an unknown tool.
    #[test]
    fn quip_calls_to_undeclared_tools_are_counted_and_not_awaited() {
        let mut adapter = adapter(&["read"]);
        let mut mapper = mapper();
        let mut events = Vec::new();
        for (call, name) in [
            ("call_1", "read"),
            ("call_2", "nope"),
            ("call_3", "mcp-x__y"),
        ] {
            events.extend(adapter.raw_item(&json!({
                "type": "function_call", "name": name, "namespace": "quip",
                "arguments": "{}", "call_id": call,
            })));
        }
        events.push(Adapter::completed(None));
        run(&mut mapper, events);
        let response = mapper.finish().unwrap();
        assert_eq!(adapter.calls, ["call_1"]);
        assert_eq!(adapter.undeclared, 2);
        assert_eq!(adapter.foreign, 0);
        let names: Vec<_> = response
            .tool_calls
            .iter()
            .map(|call| call.name.as_str())
            .collect();
        assert_eq!(names, ["read", "nope", "mcp__x__y"]);
    }

    /// Codex numbers the echo turns per `thread/inject_items`; every one is
    /// an echo, and no model turn is.
    #[test]
    fn echo_turns_are_known_by_their_prefix() {
        for (turn, echo) in [
            ("auto-compact-0", true),
            ("auto-compact-1", true),
            ("auto-compact-12", true),
            ("turn-fake-0001", false),
            ("019a-turn", false),
        ] {
            assert_eq!(is_echo_turn(&TurnId::new(turn)), echo, "{turn}");
        }
    }

    #[test]
    fn codex_records_are_not_model_output() {
        for (item, record) in [
            (
                json!({"type": "function_call_output", "call_id": "c"}),
                true,
            ),
            (json!({"type": "message", "role": "user"}), true),
            (json!({"type": "message", "role": "developer"}), true),
            (json!({"type": "message"}), true),
            (json!({"type": "message", "role": "assistant"}), false),
            (json!({"type": "reasoning"}), false),
            (json!({"type": "function_call"}), false),
            (json!({"type": "compaction"}), false),
        ] {
            assert_eq!(is_codex_record(&item), record, "{item}");
        }
    }

    /// Every item Codex reports that isn't one of its records is kept for
    /// the parking check, an item of a type Quip doesn't replay included, so
    /// the check sees what Quip's replay lacks.
    #[test]
    fn every_output_item_is_kept_for_the_parking_check() {
        let mut adapter = adapter(&["read"]);
        let mut mapper = mapper();
        let compaction =
            json!({"type": "compaction", "id": "cmp_1", "encrypted_content": "opaque"});
        let message = json!({"type": "message", "role": "assistant",
                             "content": [{"type": "output_text", "text": "Done."}]});
        let mut events = adapter.raw_item(&compaction);
        events.extend(adapter.raw_item(&message));
        events.extend(
            adapter
                .raw_item(&json!({"type": "function_call_output", "call_id": "c", "output": "x"})),
        );
        events.push(Adapter::completed(None));
        run(&mut mapper, events);
        assert_eq!(adapter.outputs, [compaction, message]);
        assert_eq!(mapper.unknown_events(), 1);
        assert_eq!(mapper.finish().unwrap().text, "Done.");
    }

    #[test]
    fn a_tool_item_quip_never_declared_fails_the_stream() {
        let mut adapter = adapter(&["read"]);
        let mut mapper = mapper();
        let events = adapter.raw_item(&json!({"type": "local_shell_call", "call_id": "x"}));
        let error = mapper.on_event(&events[0]).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Protocol);
    }

    #[test]
    fn turn_errors_keep_the_class_as_the_code_and_cut_the_message() {
        // A usage limit's message is shown as is, but still cut.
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
        assert_eq!(error.kind, ErrorKind::QuotaExhausted);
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

    /// Codex's unexpected-status error carries the upstream body and the
    /// request URL; credential shapes leave it before the cut (EP §10.3).
    #[test]
    fn turn_errors_lose_credential_shapes() {
        let sentinels = [
            "FAKE-SENTINEL-TOKEN-0123456789",
            "sk-FAKESENTINEL0123456789abcdef",
            "eyJhbGciOiJub25lIn0.eyJzdWIiOiJmYWtlIn0.ZmFrZS1zaWc",
            "FAKE-QUERY-SENTINEL-0123",
        ];
        let message = format!(
            "unexpected status 401 Unauthorized: Bearer {} rejected; key {} jwt {}, \
             url: https://gw.example/v1/responses?api-key={}",
            sentinels[0], sentinels[1], sentinels[2], sentinels[3]
        );
        // At the start and straddling the cut.
        let long = format!("{}{message}", "x".repeat(MAX_ERROR_MESSAGE_CHARS - 70));
        for message in [message, long] {
            let error = turn_error(
                &TurnError {
                    message,
                    info: None,
                },
                true,
            );
            for sentinel in sentinels {
                assert!(!error.message.contains(sentinel), "{}", error.message);
            }
            assert!(!error.message.contains("FAKE"), "{}", error.message);
            assert_eq!(error.kind, ErrorKind::UncertainResponse);
        }
    }
}
