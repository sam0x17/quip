//! A fake OpenAI-compatible model backend with harness-owned timestamps
//! (performance design 4.5 and 4.10).
//!
//! [`FakeBackend`] serves `POST /v1/chat/completions` from a queue of
//! scripted [`Response`]s and `POST /v1/tokenize` with nominal counts, on
//! `quip-test-support`'s loopback HTTP server. A response streams its deltas
//! one token per event: the first after the configured time to first token,
//! then at the configured rate, or as fast as the socket takes them. Its
//! events can be cut into chunks of a few bytes, so a tool call's arguments
//! and multi-byte characters arrive split across chunks.
//!
//! Every request leaves a [`RequestRecord`]: when it started and finished
//! arriving, its body size, when the headers, each delta and the last byte
//! were written. A request's backend time is the time from its arrival to its
//! last byte; everything a turn spends outside that belongs to the harness.

use crate::{
    report,
    synth::{AssistantScript, MODEL_CONTEXT_TOKENS, image_tokens, nominal_tokens, token_pieces},
};
use quip_test_support::{
    bounded::DEFAULT,
    http::{Body, CapturedRequest, FakeHttp, Reply, ReplyTiming},
    provider::{COMPLETIONS_PATH, TOKENIZE_PATH},
    sse,
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    num::{NonZeroU32, NonZeroUsize},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// The token rate a scenario streams at unless it sets another.
pub const DEFAULT_RATE_TOK_S: u32 = 100;
/// The time to first token a scenario waits unless it sets another.
pub const DEFAULT_TTFT: Duration = Duration::from_millis(200);

/// How fast deltas stream after the first one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rate {
    /// One delta per `1 / n` seconds.
    TokensPerSecond(NonZeroU32),
    /// As fast as the socket takes them.
    Max,
}

impl Rate {
    /// The scripted rate, or `None` for [`Rate::Max`].
    pub fn tokens_per_second(self) -> Option<u32> {
        match self {
            Rate::TokensPerSecond(rate) => Some(rate.get()),
            Rate::Max => None,
        }
    }
}

/// How a response's events are cut into chunks on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chunking {
    /// One chunk per event.
    Events,
    /// Every event in chunks of at most this many bytes, cut without regard
    /// to character boundaries. The chunks of one event are written together.
    Bytes(NonZeroUsize),
}

/// How the backend answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackendConfig {
    /// From the headers to the first delta.
    pub ttft: Duration,
    pub rate: Rate,
    pub chunking: Chunking,
    /// The `max_model_len` the tokenizer reports: the context window the
    /// scenario's daemon is started with.
    pub context_tokens: u64,
    /// The tokenizer counts this percentage of a request's nominal tokens,
    /// rounded up: 100 by default, more to stand in for a real tokenizer that
    /// counts the synthetic mix more densely than bytes divided by four.
    pub count_percent: u64,
}

impl Default for BackendConfig {
    /// 200 ms to the first token, 100 tokens per second, one chunk per event
    /// and the synthetic model's 1,048,576-token window.
    fn default() -> Self {
        Self {
            ttft: DEFAULT_TTFT,
            rate: Rate::TokensPerSecond(
                NonZeroU32::new(DEFAULT_RATE_TOK_S).expect("a nonzero rate"),
            ),
            chunking: Chunking::Events,
            context_tokens: MODEL_CONTEXT_TOKENS,
            count_percent: 100,
        }
    }
}

impl BackendConfig {
    /// The report's description of this backend.
    pub fn describe(&self) -> report::Backend {
        report::Backend {
            kind: "fake-sse".into(),
            rate_tok_s: self.rate.tokens_per_second(),
            ttft_ms: u32::try_from(self.ttft.as_millis()).ok(),
            context_tokens: Some(self.context_tokens),
        }
    }

    /// When each delta is due after the headers: the first at the time to
    /// first token, each later one a token interval after the previous.
    /// The events after the deltas are due with the last one.
    fn delta_offsets(&self, deltas: usize) -> Vec<Duration> {
        (0..deltas).map(|index| self.delta_offset(index)).collect()
    }

    /// When delta `index` is due after the headers.
    fn delta_offset(&self, index: usize) -> Duration {
        let interval = match self.rate {
            Rate::TokensPerSecond(rate) => Duration::from_secs(1) / rate.get(),
            Rate::Max => Duration::ZERO,
        };
        self.ttft + interval * u32::try_from(index).unwrap_or(u32::MAX)
    }
}

/// One model response: deltas of one token each, a finish reason, optional
/// usage and the end marker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Response {
    deltas: Vec<String>,
    tool_calls: usize,
    usage: Option<(u64, u64)>,
}

impl Default for Response {
    fn default() -> Self {
        Self::new()
    }
}

impl Response {
    /// A response with no deltas yet; it finishes with `stop`.
    pub fn new() -> Self {
        Self {
            deltas: Vec::new(),
            tool_calls: 0,
            usage: None,
        }
    }

    /// A text answer, one delta per nominal token.
    pub fn text(text: &str) -> Self {
        Self::new().with_text(text)
    }

    /// Appends reasoning deltas.
    pub fn with_thinking(mut self, text: &str) -> Self {
        self.deltas
            .extend(token_pieces(text).iter().map(|token| sse::thinking(token)));
        self
    }

    /// Appends text deltas.
    pub fn with_text(mut self, text: &str) -> Self {
        self.deltas
            .extend(token_pieces(text).iter().map(|token| sse::text(token)));
        self
    }

    /// Appends a tool call whose serialized arguments stream one nominal
    /// token per delta. The response then finishes with `tool_calls`.
    pub fn with_tool_call(mut self, id: &str, name: &str, arguments: &Value) -> Self {
        let index = self.tool_calls;
        let fragments = token_pieces(&arguments.to_string());
        let fragments = if fragments.is_empty() {
            vec![String::new()]
        } else {
            fragments
        };
        for (part, fragment) in fragments.iter().enumerate() {
            let entry = if part == 0 {
                json!({
                    "index": index,
                    "id": id,
                    "type": "function",
                    "function": {"name": name, "arguments": fragment},
                })
            } else {
                json!({"index": index, "function": {"arguments": fragment}})
            };
            self.deltas
                .push(sse::delta(json!({"tool_calls": [entry]}), Value::Null));
        }
        self.tool_calls += 1;
        self
    }

    /// Reports this usage after the finish reason.
    pub fn with_usage(mut self, input: u64, output: u64) -> Self {
        self.usage = Some((input, output));
        self
    }

    /// The response a generated assistant message streams, with its usage.
    pub fn from_script(script: &AssistantScript) -> Self {
        Self {
            deltas: script.delta_events(),
            tool_calls: script.calls.len(),
            usage: Some((script.usage.input, script.usage.output)),
        }
    }

    /// Deltas, each one token.
    pub fn deltas(&self) -> usize {
        self.deltas.len()
    }

    /// Every event in order: the deltas, the finish reason, the usage when
    /// set and the end marker.
    pub fn events(&self) -> Vec<String> {
        let mut events = self.deltas.clone();
        events.push(sse::finish(if self.tool_calls == 0 {
            "stop"
        } else {
            "tool_calls"
        }));
        if let Some((input, output)) = self.usage {
            events.push(sse::usage(input, output));
        }
        events.push(sse::done());
        events
    }

    /// How long after its headers the reply's last event is due.
    pub fn duration(&self, config: &BackendConfig) -> Duration {
        config.delta_offset(self.deltas.len().saturating_sub(1))
    }

    /// The reply, and the index of the last chunk of each delta.
    fn render(&self, config: &BackendConfig) -> (Reply, Vec<usize>) {
        let events = self.events();
        let delta_offsets = config.delta_offsets(self.deltas.len());
        let trailing = delta_offsets.last().copied().unwrap_or(config.ttft);
        let mut pieces = Vec::new();
        let mut schedule = Vec::new();
        let mut delta_ends = Vec::new();
        for (index, event) in events.iter().enumerate() {
            let offset = delta_offsets.get(index).copied().unwrap_or(trailing);
            let bytes = event.as_bytes();
            let chunks: Vec<&[u8]> = match config.chunking {
                Chunking::Events => vec![bytes],
                Chunking::Bytes(size) => bytes.chunks(size.get()).collect(),
            };
            for chunk in chunks {
                pieces.push(chunk.to_vec());
                schedule.push(offset);
            }
            if index < self.deltas.len() {
                delta_ends.push(pieces.len() - 1);
            }
        }
        let reply = Reply::new(200, Body::Chunks(pieces)).with_schedule(schedule);
        (reply, delta_ends)
    }
}

/// Which route a request took.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Completion,
    Tokenize,
}

/// What the backend saw of one request and wrote back, on this process's
/// monotonic clock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestRecord {
    pub route: Route,
    pub status: u16,
    /// The first bytes of the request arrived.
    pub request_started: Instant,
    /// The whole request had been read.
    pub received: Instant,
    /// The request body's length.
    pub request_bytes: usize,
    pub headers_sent: Option<Instant>,
    /// When each delta event had been written in full, in order.
    pub deltas: Vec<Instant>,
    /// The final byte of the reply had been written; `None` if the client
    /// went away first.
    pub last_byte: Option<Instant>,
    /// Body bytes written, before chunk framing.
    pub response_bytes: usize,
    /// The count a tokenizer request was answered with.
    pub tokens: Option<u64>,
}

impl RequestRecord {
    /// When the first delta had been written.
    pub fn first_delta(&self) -> Option<Instant> {
        self.deltas.first().copied()
    }

    /// From the request's arrival to its last byte: the backend's share.
    pub fn backend_time(&self) -> Option<Duration> {
        Some(self.last_byte?.saturating_duration_since(self.received))
    }

    /// From the request's arrival to its first delta.
    pub fn time_to_first_delta(&self) -> Option<Duration> {
        Some(self.first_delta()?.saturating_duration_since(self.received))
    }
}

/// What the backend remembers of a reply until its timing arrives.
#[derive(Clone, Debug)]
enum Plan {
    Completion { delta_ends: Vec<usize> },
    Tokenize { count: u64 },
}

struct State {
    config: BackendConfig,
    queue: Mutex<VecDeque<Response>>,
    plans: Mutex<HashMap<u64, Plan>>,
    next_tag: AtomicU64,
    /// The longest schedule of a reply served so far, which bounds how
    /// long [`FakeBackend::finish`] waits.
    longest: Mutex<Duration>,
}

impl State {
    fn queue(&self) -> MutexGuard<'_, VecDeque<Response>> {
        self.queue.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn plans(&self) -> MutexGuard<'_, HashMap<u64, Plan>> {
        self.plans.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn longest(&self) -> MutexGuard<'_, Duration> {
        self.longest
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Joins each reply's timing with what the backend planned for it.
    fn records(&self, timings: Vec<ReplyTiming>) -> Vec<RequestRecord> {
        let plans = self.plans();
        timings
            .into_iter()
            .filter_map(|timing| {
                let (route, deltas, tokens) = match plans.get(&timing.tag?)? {
                    Plan::Completion { delta_ends } => (
                        Route::Completion,
                        delta_ends
                            .iter()
                            .map_while(|end| timing.pieces.get(*end).copied())
                            .collect(),
                        None,
                    ),
                    Plan::Tokenize { count } => (Route::Tokenize, Vec::new(), Some(*count)),
                };
                Some(RequestRecord {
                    route,
                    status: timing.status,
                    request_started: timing.request_started,
                    received: timing.received,
                    request_bytes: timing.request_body_bytes,
                    headers_sent: timing.headers_sent,
                    deltas,
                    last_byte: timing.completed,
                    response_bytes: timing.body_bytes_written,
                    tokens,
                })
            })
            .collect()
    }

    fn answer(&self, request: &CapturedRequest) -> Result<Reply, String> {
        let tag = self.next_tag.fetch_add(1, Ordering::Relaxed);
        let (reply, plan) = match (request.method.as_str(), request.path()) {
            ("POST", COMPLETIONS_PATH) => {
                let response = self.queue().pop_front().ok_or_else(|| {
                    "no scripted response is left for this completion request".to_owned()
                })?;
                let (reply, delta_ends) = response.render(&self.config);
                let duration = response.duration(&self.config);
                let mut longest = self.longest();
                *longest = (*longest).max(duration);
                (reply, Plan::Completion { delta_ends })
            }
            ("POST", TOKENIZE_PATH) => {
                let body: Value = serde_json::from_slice(&request.body)
                    .map_err(|_| "the token-count request is not JSON".to_owned())?;
                if !body["messages"].is_array() {
                    return Err("the token-count request has no messages".into());
                }
                let count = nominal_request_tokens(&body)
                    .saturating_mul(self.config.count_percent)
                    .div_ceil(100)
                    .max(1);
                let reply = count_reply(count, self.config.context_tokens);
                (reply, Plan::Tokenize { count })
            }
            (method, path) => return Err(format!("unexpected request {method} {path}")),
        };
        self.plans().insert(tag, plan);
        Ok(reply.with_tag(tag))
    }
}

/// An oMLX `/tokenize` answer: `count` token IDs, written without building
/// a JSON value per token.
fn count_reply(count: u64, max_model_len: u64) -> Reply {
    let tokens = usize::try_from(count).unwrap_or(usize::MAX);
    let mut body = format!("{{\"count\":{count},\"max_model_len\":{max_model_len},\"tokens\":[");
    body.reserve(tokens.saturating_mul(2));
    for index in 0..tokens {
        body.push_str(if index == 0 { "1" } else { ",1" });
    }
    body.push_str("]}");
    Reply::new(200, Body::Raw(body.into_bytes())).with_header("Content-Type", "application/json")
}

/// The nominal tokens of a chat request body (performance design 4.3.2):
/// each message's text, reasoning and tool-call arguments by their UTF-8
/// bytes divided by four, rounded up; each tool definition by its serialized
/// bytes; each image part as one 512x512 image. At least one, as a chat
/// template always adds some.
pub fn nominal_request_tokens(body: &Value) -> u64 {
    let text = |value: &Value| value.as_str().map_or(0, nominal_tokens);
    let mut tokens = 0;
    for message in body["messages"].as_array().into_iter().flatten() {
        tokens += match &message["content"] {
            Value::String(content) => nominal_tokens(content),
            Value::Array(parts) => parts
                .iter()
                .map(|part| match part["type"].as_str() {
                    Some("image_url" | "image") => image_tokens(),
                    _ => text(&part["text"]),
                })
                .sum(),
            _ => 0,
        };
        tokens += text(&message["reasoning_content"]) + text(&message["reasoning"]);
        for call in message["tool_calls"].as_array().into_iter().flatten() {
            tokens += text(&call["function"]["arguments"]);
        }
    }
    for tool in body["tools"].as_array().into_iter().flatten() {
        tokens += nominal_tokens(&tool.to_string());
    }
    tokens.max(1)
}

/// A running fake backend. Dropping it stops the server.
pub struct FakeBackend {
    http: FakeHttp,
    state: Arc<State>,
}

impl FakeBackend {
    /// Starts on an unused loopback port with an empty response queue.
    pub async fn start(config: BackendConfig) -> Self {
        let state = Arc::new(State {
            config,
            queue: Mutex::new(VecDeque::new()),
            plans: Mutex::new(HashMap::new()),
            next_tag: AtomicU64::new(0),
            longest: Mutex::new(Duration::ZERO),
        });
        let responder = state.clone();
        let http = FakeHttp::respond_with(move |request| responder.answer(request)).await;
        Self { http, state }
    }

    pub fn config(&self) -> &BackendConfig {
        &self.state.config
    }

    /// Queues a response for the next completion request that has none.
    pub fn push(&self, response: Response) {
        self.state.queue().push_back(response);
    }

    /// Queues responses in order.
    pub fn extend(&self, responses: impl IntoIterator<Item = Response>) {
        self.state.queue().extend(responses);
    }

    /// Responses still queued.
    pub fn remaining(&self) -> usize {
        self.state.queue().len()
    }

    /// The completions URL, for `daemon run --endpoint`.
    pub fn endpoint(&self) -> String {
        self.http.url(COMPLETIONS_PATH)
    }

    /// The token-count URL, for `daemon run --tokenizer-endpoint`.
    pub fn tokenizer_endpoint(&self) -> String {
        self.http.url(TOKENIZE_PATH)
    }

    /// The underlying server, for its captured requests.
    pub fn http(&self) -> &FakeHttp {
        &self.http
    }

    /// Records of the requests whose replies have ended, in arrival order.
    pub fn records(&self) -> Vec<RequestRecord> {
        self.state.records(self.http.timings())
    }

    /// Waits for the first completion to end, regardless of how many
    /// tokenizer requests precede it. This lets the terminal observe a
    /// stream without the harness polling the daemon during generation.
    pub(crate) async fn first_completion(
        &self,
        timeout: Duration,
    ) -> Result<RequestRecord, String> {
        let ended = |timings: &[ReplyTiming]| {
            let plans = self.state.plans();
            timings.iter().any(|timing| {
                matches!(
                    timing.tag.and_then(|tag| plans.get(&tag)),
                    Some(Plan::Completion { .. })
                )
            })
        };
        let timings = tokio::time::timeout(timeout, self.http.wait_for_timings(ended))
            .await
            .map_err(|_| format!("no completion ended within {timeout:?}"))?;
        self.state
            .records(timings)
            .into_iter()
            .find(|record| record.route == Route::Completion)
            .ok_or_else(|| "missing completion record".into())
    }

    /// Waits up to `timeout` until `n` of the backend's replies have ended,
    /// and returns the records. A request it could not answer (no response
    /// queued, an unknown route) leaves no record and is not counted;
    /// [`finish`](Self::finish) reports it.
    pub async fn wait_for_records(
        &self,
        n: usize,
        timeout: Duration,
    ) -> Result<Vec<RequestRecord>, String> {
        let answered = |timings: &[ReplyTiming]| {
            timings.iter().filter(|timing| timing.tag.is_some()).count() >= n
        };
        match tokio::time::timeout(timeout, self.http.wait_for_timings(answered)).await {
            Ok(timings) => Ok(self.state.records(timings)),
            Err(_) => {
                let mut error = format!(
                    "the fake backend ended {} of {n} replies within {timeout:?}",
                    self.records().len()
                );
                let problems = self.http.problems();
                if !problems.is_empty() {
                    error.push_str(&format!("; {}", problems.join("; ")));
                }
                Err(error)
            }
        }
    }

    /// Waits for every reply to be sent, stops the server and returns the
    /// records. The wait is bounded by the longest schedule of a reply sent
    /// or still queued, plus quip-test-support's [`DEFAULT`] bound, so a long
    /// paced stream can end, even one whose request arrives during the wait.
    /// Fails if a request was unexpected or malformed, or found no response
    /// queued, or a reply was still being sent at the bound.
    pub async fn finish(self) -> Result<Vec<RequestRecord>, String> {
        let bound = self.finish_bound();
        self.finish_within(bound).await
    }

    fn finish_bound(&self) -> Duration {
        let config = &self.state.config;
        let queued = self
            .state
            .queue()
            .iter()
            .map(|response| response.duration(config))
            .max()
            .unwrap_or_default();
        DEFAULT + queued.max(*self.state.longest())
    }

    /// [`finish`](Self::finish) with another bound on the wait for replies
    /// still being sent.
    pub async fn finish_within(self, timeout: Duration) -> Result<Vec<RequestRecord>, String> {
        let (_, timings) = self.http.try_finish_timed_within(timeout).await?;
        Ok(self.state.records(timings))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synth::{self, Profile, SseScriptSink};
    use quip_models::{
        AssistantResponse, CompletionRequest, EndpointConfig, FinishReason, ModelEvent,
        OpenAiProvider, ProviderProfile, RequestMessage, StreamLimits,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const WAIT: Duration = Duration::from_secs(10);

    fn client(backend: &FakeBackend) -> OpenAiProvider {
        OpenAiProvider::new(
            EndpointConfig::new(&backend.endpoint())
                .unwrap()
                .with_tokenizer_endpoint(&backend.tokenizer_endpoint())
                .unwrap(),
            ProviderProfile::qwen_omlx("fixture-qwen"),
            StreamLimits::default(),
        )
        .unwrap()
    }

    fn request(text: &str) -> CompletionRequest {
        CompletionRequest {
            messages: vec![
                RequestMessage::system("Be brief."),
                RequestMessage::user(text),
            ],
            ..Default::default()
        }
    }

    /// Streams one request and returns the response and when each text or
    /// reasoning event reached the client.
    async fn complete(client: &OpenAiProvider, text: &str) -> (AssistantResponse, Vec<Instant>) {
        let mut stream = client.stream(request(text)).await.unwrap();
        let mut arrivals = Vec::new();
        while let Some(event) = stream.next_event().await.unwrap() {
            if matches!(event, ModelEvent::Text(_) | ModelEvent::Thinking(_)) {
                arrivals.push(Instant::now());
            }
        }
        (stream.result().cloned().unwrap(), arrivals)
    }

    fn unpaced(chunking: Chunking) -> BackendConfig {
        BackendConfig {
            ttft: Duration::ZERO,
            rate: Rate::Max,
            chunking,
            ..BackendConfig::default()
        }
    }

    fn bytes(size: usize) -> Chunking {
        Chunking::Bytes(NonZeroUsize::new(size).unwrap())
    }

    #[tokio::test]
    async fn responses_reach_the_stream_client_intact_in_every_chunking() {
        let arguments = json!({"path": "src/ファイル name.rs", "note": "naïve 👩\u{200d}💻"});
        let response = Response::new()
            .with_thinking("Considering the café's 思考 carefully.")
            .with_text("Hello λ — ünïcode 🚀 done.")
            .with_tool_call("call_1", "read", &arguments)
            .with_tool_call("call_2", "ls", &json!({}))
            .with_usage(120, 33);
        for chunking in [Chunking::Events, bytes(1), bytes(3), bytes(7)] {
            let backend = FakeBackend::start(unpaced(chunking)).await;
            backend.push(response.clone());
            let (answer, _) = complete(&client(&backend), "go").await;
            assert_eq!(answer.thinking, "Considering the café's 思考 carefully.");
            assert_eq!(answer.text, "Hello λ — ünïcode 🚀 done.");
            assert_eq!(answer.finish_reason, FinishReason::ToolCalls);
            assert_eq!(answer.tool_calls.len(), 2, "{chunking:?}");
            assert_eq!(
                (
                    answer.tool_calls[0].id.as_str(),
                    answer.tool_calls[0].name.as_str()
                ),
                ("call_1", "read")
            );
            assert_eq!(answer.tool_calls[0].arguments, arguments);
            assert_eq!(answer.tool_calls[1].arguments, json!({}));
            assert_eq!((answer.usage.input, answer.usage.output), (120, 33));
            let records = backend.finish().await.unwrap();
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].route, Route::Completion);
            assert_eq!(records[0].deltas.len(), response.deltas());
            assert_eq!(
                records[0].response_bytes,
                response.events().concat().len(),
                "{chunking:?}"
            );
        }
    }

    #[tokio::test]
    async fn generated_answers_replay_through_the_stream_client() {
        let mut scripts = SseScriptSink::new();
        synth::generate(Profile::Tiny, synth::DEFAULT_SEED, &mut scripts).unwrap();
        let mut chosen: Vec<&AssistantScript> = scripts
            .scripts
            .iter()
            .filter(|script| !script.calls.is_empty())
            .take(3)
            .collect();
        chosen.extend(
            scripts
                .scripts
                .iter()
                .filter(|script| script.calls.is_empty())
                .take(2),
        );
        assert_eq!(chosen.len(), 5);
        let backend = FakeBackend::start(unpaced(bytes(5))).await;
        backend.extend(chosen.iter().map(|script| Response::from_script(script)));
        let client = client(&backend);
        for script in &chosen {
            let (answer, _) = complete(&client, "continue").await;
            assert_eq!(answer.thinking, script.reasoning.concat());
            assert_eq!(answer.text, script.text.concat());
            let calls: Vec<(String, String, String)> = answer
                .tool_calls
                .iter()
                .map(|call| {
                    (
                        call.id.clone(),
                        call.name.clone(),
                        call.arguments.to_string(),
                    )
                })
                .collect();
            let expected: Vec<(String, String, String)> = script
                .calls
                .iter()
                .map(|call| (call.id.clone(), call.name.clone(), call.fragments.concat()))
                .collect();
            assert_eq!(calls, expected);
            assert_eq!(
                (answer.usage.input, answer.usage.output),
                (script.usage.input, script.usage.output)
            );
        }
        assert_eq!(backend.remaining(), 0);
        assert_eq!(backend.finish().await.unwrap().len(), 5);
    }

    #[tokio::test]
    async fn deltas_follow_the_first_token_delay_at_the_scripted_rate() {
        let config = BackendConfig {
            ttft: Duration::from_millis(80),
            rate: Rate::TokensPerSecond(NonZeroU32::new(200).unwrap()),
            ..BackendConfig::default()
        };
        assert_eq!(
            config.describe(),
            report::Backend {
                kind: "fake-sse".into(),
                rate_tok_s: Some(200),
                ttft_ms: Some(80),
                context_tokens: Some(MODEL_CONTEXT_TOKENS),
            }
        );
        // Keep the same 5 ms cadence over half a second. On a busy runner
        // the first wake alone can be over 100 ms late. A short stream
        // then looks like a backend that buffered every token to the end.
        const TOKENS: usize = 101;
        let expected = (0..=100)
            .map(|index| Duration::from_millis(80 + 5 * index))
            .collect::<Vec<_>>();
        assert_eq!(config.delta_offsets(TOKENS), expected);
        let last_due = *expected.last().unwrap();
        let backend = FakeBackend::start(config).await;
        let text = "abcd".repeat(TOKENS);
        backend.push(Response::text(&text).with_usage(9, TOKENS.try_into().unwrap()));
        let started = Instant::now();
        let (answer, arrivals) = complete(&client(&backend), "pace me").await;
        assert_eq!(answer.text, text);
        let record = &backend.wait_for_records(1, WAIT).await.unwrap()[0];
        assert_eq!(record.route, Route::Completion);
        assert_eq!(record.status, 200);
        assert!(record.request_bytes > 0);
        assert!(started <= record.request_started);
        assert!(record.request_started <= record.received);
        let headers = record.headers_sent.unwrap();
        assert!(record.received <= headers);
        assert_eq!(record.deltas.len(), TOKENS);
        let first = record.first_delta().unwrap();
        assert!(first >= headers + Duration::from_millis(80), "{record:?}");
        // Each delta is due one 5 ms interval after the one before, so none
        // is written early. A busy machine can only make them late.
        for (index, (written, due)) in record.deltas.iter().zip(expected).enumerate() {
            assert!(*written >= headers + due, "delta {index}: {record:?}");
        }
        assert!(record.deltas.windows(2).all(|pair| pair[0] <= pair[1]));
        // A writer that holds all deltas until the last deadline must fail
        // even if it yields to the client after every write.
        assert!(first < headers + last_due, "{record:?}");
        let last = record.last_byte.unwrap();
        assert!(last >= record.deltas[TOKENS - 1]);
        assert!(record.time_to_first_delta().unwrap() >= Duration::from_millis(80));
        assert!(record.backend_time().unwrap() >= last_due);
        assert_eq!(record.backend_time(), Some(last - record.received));
        // The client saw the tokens as the backend wrote them, not all at
        // once at the end: each after it was written, and the first before
        // the last was written. Comparing the two spreads instead failed
        // whenever the machine paused the test between the first write and
        // its arrival, which a loaded machine does for 10 ms or more; the
        // order holds however long such a pause, because the client and the
        // backend share one thread that runs the client between writes.
        assert_eq!(arrivals.len(), TOKENS);
        for (index, (arrived, written)) in arrivals.iter().zip(&record.deltas).enumerate() {
            assert!(arrived >= written, "delta {index}: {arrivals:?} {record:?}");
        }
        assert!(
            arrivals[0] < record.deltas[TOKENS - 1],
            "{arrivals:?} {record:?}"
        );
        backend.finish().await.unwrap();
    }

    #[tokio::test]
    async fn a_completion_wait_skips_the_tokenizer_and_dates_whole_deltas() {
        let backend = FakeBackend::start(unpaced(bytes(1))).await;
        let client = client(&backend);
        client.count_tokens(&request("count")).await.unwrap();
        backend.push(Response::text("abcd0123"));
        let (record, _) = tokio::join!(backend.first_completion(WAIT), complete(&client, "stream"));
        let record = record.unwrap();
        assert_eq!(record.route, Route::Completion);
        assert_eq!(record.deltas.len(), 2);
        assert!(record.last_byte.unwrap() >= record.deltas[1]);
        let records = backend.finish().await.unwrap();
        assert_eq!(records[0].route, Route::Tokenize);
        assert_eq!(records[1], record);
    }

    #[tokio::test]
    async fn the_tokenizer_answers_nominal_counts_with_the_configured_window() {
        let backend = FakeBackend::start(BackendConfig {
            context_tokens: 32_768,
            ..BackendConfig::default()
        })
        .await;
        let client = client(&backend);
        let prompt = "x".repeat(401);
        let count = client.count_tokens(&request(&prompt)).await.unwrap();
        assert_eq!(count.backend_max_model_len, Some(32_768));
        let body = backend.http().requests()[0].json();
        assert_eq!(count.input_tokens, nominal_request_tokens(&body));
        // 401 bytes are 101 tokens, the system prompt 3.
        assert_eq!(count.input_tokens, 101 + 3);
        let record = &backend.wait_for_records(1, WAIT).await.unwrap()[0];
        assert_eq!(record.route, Route::Tokenize);
        assert_eq!(record.tokens, Some(104));
        assert!(record.deltas.is_empty());
        assert!(record.last_byte.is_some());
        backend.finish().await.unwrap();
    }

    #[tokio::test]
    async fn the_tokenizer_can_count_more_densely_than_nominal() {
        let backend = FakeBackend::start(BackendConfig {
            count_percent: 110,
            ..BackendConfig::default()
        })
        .await;
        let client = client(&backend);
        let count = client
            .count_tokens(&request(&"x".repeat(401)))
            .await
            .unwrap();
        // 104 nominal tokens, at 110% and rounded up.
        assert_eq!(count.input_tokens, 115);
        backend.finish().await.unwrap();
    }

    #[test]
    fn nominal_counts_cover_every_part_of_a_chat_request() {
        let tool = json!({"type": "function", "function": {"name": "read", "parameters": {}}});
        let body = json!({
            "messages": [
                {"role": "system", "content": "12345"},
                {"role": "user", "content": [
                    {"type": "text", "text": "1234"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
                ]},
                {"role": "assistant", "content": "123456789", "reasoning_content": "12",
                 "tool_calls": [{"id": "c", "type": "function",
                                 "function": {"name": "read", "arguments": "{\"a\":1}"}}]},
                {"role": "tool", "tool_call_id": "c", "content": ""},
            ],
            "tools": [tool],
        });
        let expected = 2 + 1 + image_tokens() + 3 + 1 + 2 + nominal_tokens(&tool.to_string());
        assert_eq!(nominal_request_tokens(&body), expected);
        assert_eq!(nominal_request_tokens(&json!({"messages": []})), 1);
    }

    #[tokio::test]
    async fn an_empty_queue_or_an_unknown_route_fails_the_request_and_finish() {
        let backend = FakeBackend::start(unpaced(Chunking::Events)).await;
        let error = client(&backend)
            .stream(request("anyone?"))
            .await
            .unwrap_err();
        assert!(!error.message.is_empty());
        let error = backend.finish().await.unwrap_err();
        assert!(error.contains("no scripted response"), "{error}");

        let backend = FakeBackend::start(unpaced(Chunking::Events)).await;
        assert!(unknown_route(&backend).await.starts_with(b"HTTP/1.1 400"));
        let error = backend.finish().await.unwrap_err();
        assert!(
            error.contains("unexpected request GET /v1/models"),
            "{error}"
        );
    }

    /// Sends a request the backend has no route for and reads the answer.
    async fn unknown_route(backend: &FakeBackend) -> Vec<u8> {
        let mut stream = tokio::net::TcpStream::connect(backend.http().address())
            .await
            .unwrap();
        stream
            .write_all(b"GET /v1/models HTTP/1.1\r\nHost: fixture\r\n\r\n")
            .await
            .unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        response
    }

    #[tokio::test]
    async fn waiting_for_records_counts_only_answered_requests_and_fails_at_its_bound() {
        let backend = FakeBackend::start(unpaced(Chunking::Events)).await;
        // The refused request ends a reply but leaves no record.
        assert!(unknown_route(&backend).await.starts_with(b"HTTP/1.1 400"));
        assert_eq!(backend.http().timings().len(), 1);
        assert!(backend.records().is_empty());
        let error = backend
            .wait_for_records(1, Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(error.contains("ended 0 of 1 replies"), "{error}");
        assert!(
            error.contains("unexpected request GET /v1/models"),
            "{error}"
        );
        backend.push(Response::text("an answer"));
        let (answer, _) = complete(&client(&backend), "go").await;
        assert_eq!(answer.text, "an answer");
        let records = backend.wait_for_records(1, WAIT).await.unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].route, Route::Completion);
        assert!(backend.finish().await.is_err());
    }

    #[tokio::test]
    async fn finish_waits_for_the_longest_scheduled_reply() {
        // At the default 100 tokens per second, 1,200 tokens stream for
        // longer than quip-test-support's bound.
        let config = BackendConfig::default();
        let long = Response::text(&"abcd".repeat(1_200));
        assert_eq!(long.deltas(), 1_200);
        assert_eq!(
            long.duration(&config),
            DEFAULT_TTFT + Duration::from_millis(11_990)
        );
        assert!(long.duration(&config) > DEFAULT);
        assert_eq!(Response::new().duration(&config), DEFAULT_TTFT);

        // A queued reply counts before its request arrives.
        let backend = FakeBackend::start(config).await;
        backend.extend([Response::new(), long.clone(), Response::text("x")]);
        assert_eq!(backend.finish_bound(), DEFAULT + long.duration(&config));
        assert_eq!(backend.finish().await.unwrap(), []);

        // A reply due over 390 ms: finish's bound covers it, a 50 ms bound
        // does not.
        let short = Response::text(&"abcd".repeat(20));
        for bounded in [false, true] {
            let backend = FakeBackend::start(config).await;
            assert_eq!(backend.finish_bound(), DEFAULT);
            backend.push(short.clone());
            assert_eq!(backend.finish_bound(), DEFAULT + short.duration(&config));
            let client = client(&backend);
            let streaming = tokio::spawn(async move {
                let mut stream = client.stream(request("go")).await?;
                while stream.next_event().await?.is_some() {}
                Ok::<_, quip_models::ModelError>(())
            });
            backend.http().wait_for_request(1).await;
            if bounded {
                let error = backend
                    .finish_within(Duration::from_millis(50))
                    .await
                    .unwrap_err();
                assert!(
                    error.contains("still being received or answered"),
                    "{error}"
                );
                assert!(streaming.await.unwrap().is_err());
            } else {
                // Once its request has been read the reply is no longer
                // queued, and it still counts.
                tokio::time::timeout(WAIT, async {
                    while backend.remaining() > 0 {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .unwrap();
                assert_eq!(backend.finish_bound(), DEFAULT + short.duration(&config));
                let records = backend.finish().await.unwrap();
                assert!(records[0].last_byte.is_some());
                streaming.await.unwrap().unwrap();
            }
        }
    }
}
