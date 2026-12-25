//! One step's response (CT §7, §8.1, §8.2): Claude Code's stdout frames
//! turned into `ModelEvent`s, the control protocol answered, and the model's
//! tool calls returned to Quip's loop unexecuted.
//!
//! - **Events.** Each `stream_event` is one raw Anthropic SSE event, fed
//!   through the direct path's [`EventMapper`], so text, thinking,
//!   signatures, tool input and usage render exactly as on the direct path.
//!   A step whose `assistant` frames come without stream events, Claude
//!   Code's non-streaming fallback, is replayed through the same mapper from
//!   those frames; its response is complete once an ask follows them.
//! - **Tool calls.** Claude Code asks `can_use_tool` about a call right
//!   after its block, while later blocks still stream. Each ask is held
//!   until `message_stop`, then denied with `interrupt`, and stdin closes
//!   once every call is denied or held, or at `result`. Claude Code 2.1.341
//!   asks about one call at a time, so the first denial's interrupt ends the
//!   turn without an ask for the others: it ends with `aborted_tools` and
//!   makes no second request. The response, with all its tool calls, is the
//!   step's result; Quip runs the tools. A `tools/call` that reaches the MCP
//!   server is never answered.
//! - **Ending.** After `message_stop` the idle watchdog becomes the post-stop
//!   grace: the step ends at `result`, at the end of stdout, or when the
//!   grace runs out, which kills the group; the response stands either way.
//!   A stop reason other than `end_turn`, `tool_use`, `stop_sequence` or
//!   `pause_turn` kills the group at `message_stop`, before Claude Code
//!   continues by itself, and maps as on the direct path. A second
//!   `message_start` kills it too and keeps the first response.
//! - **Failures.** A missed watchdog fails `Transport` before any stream
//!   event and `UncertainResponse` after one, with the `Timeout` cause, as
//!   the direct path's idle timeout does; a stdout line or step over its
//!   cap fails `LimitExceeded`. A `result` that reports an API error maps
//!   its status through the direct path's classifier; a `claude` that exits
//!   before it starts fails `Transport` with the start of its standard
//!   error, scrubbed. Milestone T2 completes Claude Code's own reasons (CT
//!   §11.1) and adds the audit.
//!
//! Dropping the stream cancels the step: the group is killed with `SIGKILL`
//! and the step directory removed. [`ClaudeSessionStream::next_event`] is
//! cancel safe, so a caller may race it in a `select!`: a dropped call
//! loses no line, tears no stdin write and abandons no exit.

use super::{
    Audit, MCP_SERVER, SESSION_DIR,
    audit::{AuditReport, Expectations, Finding, Records, audit, scan_debug_log},
    errors::{Signals, step_failure},
    gate::{ClaudeSessionGate, Prepared},
    process::{KillReason, StepError, StepExit, StepProcess},
    protocol::{
        self, AssistantFrame, Control, Frame, InitLabels, McpReply, McpServer, RateLimitInfo,
        ResultFrame,
    },
    provider::StepObserver,
};
use crate::{
    AssistantResponse, ErrorKind, ModelError, ModelEvent, PartialResponse, Result, StreamLimits,
    TransientCause,
    external::http::provider_code,
    wire::anthropic::{
        error::ProviderScrub,
        sse::{EventMapper, StopReason},
    },
};
use quip_external_config::{EnvView, claude::transport::LoginKind, scrub::Scrubber};
use serde_json::{Value, json};
use std::{collections::VecDeque, fmt, future::Future, pin::Pin, sync::Arc, time::Duration};

/// How long Claude Code has to print `result` after `message_stop` and the
/// denials before its group is killed (CT §8.2).
pub const POST_STOP_GRACE: Duration = Duration::from_secs(3);

/// Something a step did that a well-behaved Claude Code doesn't. Each is
/// kept on the step's [`StepReport`]; how they reach the user is milestone
/// T3's (one notice per binary and kind, CT §12.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Drift {
    /// A second `message_start`: Claude Code began another request.
    SecondRequest,
    /// `system/api_retry`, which retries at 0 should rule out.
    ApiRetry,
    /// The `assistant` frames disagree with the streamed response.
    AssistantMismatch,
    /// No stream events: the response was rebuilt from `assistant` frames.
    NonStreaming,
    /// A `tools/call` reached Quip's MCP server: something allowed a call
    /// without asking. It was never answered.
    ToolCall,
    /// No `result` within the post-stop grace; the group was killed.
    PostStopTimeout,
    /// stdout failed or ran over a cap after `message_stop`.
    OutputAfterStop,
    /// An error reason Quip doesn't map (CT §11.1).
    UnknownReason,
}

/// How a step's process ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExitReport {
    /// The exit code, `None` for a signal or when waiting failed.
    pub code: Option<i32>,
    /// Why Quip killed the group, if it did.
    pub killed: Option<KillReason>,
    /// The leader's peak memory, in bytes (CT §13).
    pub peak_rss: Option<u64>,
}

/// What a step observed besides the response: labels and counts only.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StepReport {
    /// `system/init`'s labels.
    pub init: Option<InitLabels>,
    /// `can_use_tool` requests.
    pub asks: usize,
    /// Asks answered with the denial, every one after `message_stop`:
    /// denials queued for stdin, which the next read writes first.
    pub denied: usize,
    /// `tools/call` requests held unanswered.
    pub held_calls: usize,
    /// `stream_event` frames.
    pub stream_events: usize,
    /// The `result` frame's `terminal_reason`.
    pub terminal_reason: Option<String>,
    /// The stop reason killed the group at `message_stop` (CT §8.2).
    pub hard_stop: bool,
    pub drift: Vec<Drift>,
    /// The last `rate_limit_event` (CT §11.3).
    pub rate_limit: Option<RateLimitInfo>,
    /// The lines Claude Code appended to the session file, read when the
    /// process ended (`audit = "records"`).
    pub records: Option<Records>,
    /// The step's audit (CT §12.1), once the process ended.
    pub audit: Option<AuditReport>,
    /// `None` until the process ends, and for a step cancelled or failed
    /// while its process ran, whose group is killed and reaped in the
    /// background.
    pub exit: Option<ExitReport>,
}

/// What a step's audit needs (CT §12.1).
#[derive(Clone, Debug)]
pub(crate) struct StepAudit {
    pub expectations: Expectations,
    pub mode: Audit,
    /// The lines Quip wrote to the session file.
    pub written: usize,
    pub session_file: String,
    /// The gate that acts on the audit, with the step's calibration.
    pub gate: Option<(ClaudeSessionGate, Prepared)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Before `message_stop`: asks are held.
    Streaming,
    /// After `message_stop`: asks are denied as they come, and the post-stop
    /// grace runs.
    Stopped,
    /// The process is gone and the outcome known.
    Done,
}

/// A process's exit in progress ([`StepProcess::finish`]).
type Exiting = Pin<Box<dyn Future<Output = StepExit> + Send>>;

/// A running step's response. Partial output stays readable after a
/// failure; only [`Self::result`] is executable.
pub struct ClaudeSessionStream {
    process: Option<StepProcess>,
    /// The process's exit once the step ends, kept here so that a dropped
    /// [`Self::next_event`] resumes it; dropping it kills the group.
    exiting: Option<Exiting>,
    mapper: EventMapper,
    server: McpServer,
    events: VecDeque<ModelEvent>,
    phase: Phase,
    /// `can_use_tool` request ids waiting for `message_stop`.
    held_asks: Vec<String>,
    /// The blocks of the `assistant` frames, for the cross-check and the
    /// non-streaming fallback.
    assistant: Vec<Value>,
    /// The last non-error `assistant` frame, without its blocks.
    last_assistant: Option<AssistantFrame>,
    api_error: Option<AssistantFrame>,
    outcome: Option<ResultFrame>,
    report: StepReport,
    result: Option<AssistantResponse>,
    failure: Option<ModelError>,
    error_reported: bool,
    /// The chat's snapshot, whose credentials are scrubbed from errors.
    snapshot: Arc<EnvView>,
    /// The resolution's scrubber, applied after the snapshot's.
    resolution: Option<ProviderScrub>,
    limits: StreamLimits,
    grace: Duration,
    /// The wire model, for the errors that name it.
    model: String,
    audit: Option<StepAudit>,
    /// Hears the step's rate-limit events and a signed-out failure.
    observer: Option<Arc<dyn StepObserver>>,
    /// Whether the step's events reach a user, so a rate-limit warning may
    /// be shown.
    notify: bool,
    /// The route's login kind, which words a refusal of its login.
    login: Option<LoginKind>,
}

impl fmt::Debug for ClaudeSessionStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClaudeSessionStream")
            .field("process", &self.process)
            .field("exiting", &self.exiting.is_some())
            .field("phase", &self.phase)
            .field("report", &self.report)
            .field("complete", &self.result.is_some())
            .field("failed", &self.failure.is_some())
            .finish()
    }
}

/// A step's scrubber (CT §8.1): the snapshot's credential values and the
/// credential shapes, then the resolution's scrubber, which also knows the
/// values the snapshot doesn't, such as a token in the env block of Claude
/// Code's settings.
pub(crate) fn step_scrub(
    snapshot: &Arc<EnvView>,
    resolution: Option<&ProviderScrub>,
) -> ProviderScrub {
    let snapshot = Arc::clone(snapshot);
    let resolution = resolution.cloned();
    ProviderScrub::new(move |text| {
        let text = Scrubber::from_env(&snapshot).scrub(text);
        match &resolution {
            Some(resolution) => resolution.scrub(&text),
            None => text,
        }
    })
}

impl ClaudeSessionStream {
    pub(crate) fn new(
        process: StepProcess,
        mapper: EventMapper,
        server: McpServer,
        (snapshot, resolution): (Arc<EnvView>, Option<ProviderScrub>),
        limits: StreamLimits,
        grace: Duration,
    ) -> Self {
        Self {
            process: Some(process),
            exiting: None,
            mapper,
            server,
            events: VecDeque::new(),
            phase: Phase::Streaming,
            held_asks: Vec::new(),
            assistant: Vec::new(),
            last_assistant: None,
            api_error: None,
            outcome: None,
            report: StepReport::default(),
            result: None,
            failure: None,
            error_reported: false,
            snapshot,
            resolution,
            limits,
            grace,
            model: String::new(),
            audit: None,
            observer: None,
            notify: true,
            login: None,
        }
    }

    /// The step's audit, and the model its errors name.
    pub(crate) fn with_audit(mut self, model: &str, audit: Option<StepAudit>) -> Self {
        self.model = model.to_owned();
        self.audit = audit;
        self
    }

    /// Events handed out before the response's own: the gate's notices.
    pub(crate) fn with_notices(mut self, notices: impl IntoIterator<Item = String>) -> Self {
        self.events
            .extend(notices.into_iter().map(ModelEvent::Notice));
        self
    }

    /// Who hears the step's rate-limit events and a signed-out failure;
    /// `notify` when the step's events reach a user.
    pub(crate) fn with_observer(
        mut self,
        observer: Option<Arc<dyn StepObserver>>,
        notify: bool,
    ) -> Self {
        self.observer = observer;
        self.notify = notify;
        self
    }

    /// The route's login kind, which words a step refused for its login
    /// and says whether the observer hears it as signed out.
    pub(crate) fn with_login(mut self, login: Option<LoginKind>) -> Self {
        self.login = login;
        self
    }

    /// What streamed so far. Never executable.
    pub fn partial(&self) -> &PartialResponse {
        self.mapper.partial()
    }

    pub fn result(&self) -> Option<&AssistantResponse> {
        self.result.as_ref()
    }

    pub fn failure(&self) -> Option<&ModelError> {
        self.failure.as_ref()
    }

    /// The model id `message_start` named.
    pub fn served_model(&self) -> Option<&str> {
        self.mapper.served_model()
    }

    /// What the step observed besides the response.
    pub fn report(&self) -> &StepReport {
        &self.report
    }

    /// Whether Claude Code stripped the history's thinking and sent again,
    /// as its records or debug log report (CT §6.2, §11.2): the executor
    /// sets the chat's `seal_epoch`, and runs no strip of its own.
    pub fn seals_stripped(&self) -> bool {
        self.report
            .audit
            .as_ref()
            .is_some_and(AuditReport::thinking_stripped)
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

    /// Cancels the step: kills the group and removes the step directory.
    pub fn cancel(&mut self) {
        if self.result.is_none() && self.failure.is_none() {
            self.fail(ModelError::new(
                ErrorKind::Cancelled,
                "model request cancelled",
            ));
        }
    }

    /// The next event, `None` once the step has ended and its result is
    /// known.
    ///
    /// # Cancel safety
    ///
    /// Cancel safe: the executor races it with its progress flush in a
    /// `select!`, so a call is dropped routinely. Nothing a call has done is
    /// lost with it. A partial stdout line stays in the step, the lines a
    /// frame queued for stdin stay queued until written whole, and an exit
    /// in progress stays in the stream: the next call writes the rest, reads
    /// on, or waits for the same exit. Frames are handled without waiting,
    /// so a dropped call never leaves one half handled. Only
    /// [`Self::cancel`], or dropping the stream, kills the step.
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
            if self.phase == Phase::Done {
                return Ok(None);
            }
            let Some(process) = self.process.as_mut() else {
                self.end().await;
                continue;
            };
            // The answers the frames before queued. A write that fails or
            // misses the watchdog means claude has stopped reading, and
            // the reads that follow show it.
            let _ = process.flush().await;
            match process.next_line().await {
                Ok(Some(line)) => self.on_line(&line),
                Ok(None) => self.exit(),
                Err(error) => self.on_step_error(error),
            }
        }
    }

    fn drift(&mut self, drift: Drift) {
        if !self.report.drift.contains(&drift) {
            self.report.drift.push(drift);
        }
    }

    fn started(&self) -> bool {
        self.report.stream_events > 0
    }

    fn scrub(&self) -> ProviderScrub {
        step_scrub(&self.snapshot, self.resolution.as_ref())
    }

    /// Fails the step: drops the process, which kills the group, removes the
    /// step directory and reaps the leader in the background.
    fn fail(&mut self, mut error: ModelError) {
        let scrubber = self.scrub();
        error.message = scrubber.scrub(&error.message);
        error.provider_code = error
            .provider_code
            .and_then(|code| provider_code(&scrubber.scrub(&code)));
        self.process = None;
        self.exiting = None;
        self.events.clear();
        self.held_asks.clear();
        if error.kind == ErrorKind::Authentication
            && super::errors::refused_login(&mut error, self.login)
            && let Some(observer) = &self.observer
        {
            observer.signed_out();
        }
        self.failure = Some(error);
        self.phase = Phase::Done;
    }

    fn on_step_error(&mut self, error: StepError) {
        if self.phase == Phase::Stopped {
            // The response is complete: whatever happens to stdout now, it
            // stands.
            self.drift(match error {
                StepError::IdleTimeout(_) => Drift::PostStopTimeout,
                _ => Drift::OutputAfterStop,
            });
            self.exit();
        } else {
            let started = self.started();
            self.fail(step_error(error, started));
        }
    }

    /// Handles one stdout frame. It never waits: what it writes is queued
    /// for the next [`Self::next_event`] round, and an ending step's exit
    /// is started for [`Self::end`] to wait for.
    fn on_line(&mut self, line: &[u8]) {
        match Frame::parse(line) {
            Frame::StreamEvent(event) => self.on_event(&event),
            Frame::ControlRequest {
                request_id,
                request,
            } => self.on_control(request_id, request),
            Frame::Assistant(frame) => self.on_assistant(frame),
            Frame::Result(result) => {
                self.report.terminal_reason = result.terminal_reason.clone();
                self.outcome = Some(result);
                self.exit();
            }
            Frame::Init(labels) => self.on_init(labels),
            Frame::ApiRetry => self.drift(Drift::ApiRetry),
            Frame::RateLimit(info) => {
                if let Some(notice) = self
                    .observer
                    .as_ref()
                    .and_then(|observer| observer.rate_limit(&info, self.notify))
                {
                    self.events.push_back(ModelEvent::Notice(notice));
                }
                self.report.rate_limit = Some(info);
            }
            Frame::ControlResponse | Frame::Other | Frame::Invalid => {}
        }
    }

    /// `system/init`: a version other than the step's calibration's ends
    /// the step before its request (CT §12.3).
    fn on_init(&mut self, labels: InitLabels) {
        let changed = self
            .audit
            .as_ref()
            .and_then(|audit| audit.gate.as_ref())
            .and_then(|(gate, prepared)| {
                let reported = labels.version.as_deref()?;
                (reported != prepared.version).then(|| gate.version_changed(prepared, reported))
            });
        self.report.init = Some(labels);
        if let Some(error) = changed {
            self.fail(error);
        }
    }

    fn on_event(&mut self, event: &Value) {
        self.report.stream_events = self.report.stream_events.saturating_add(1);
        if self.report.stream_events > self.limits.max_events {
            self.fail(ModelError::new(
                ErrorKind::LimitExceeded,
                "model stream exceeded its event limit",
            ));
            return;
        }
        if self.phase == Phase::Stopped {
            // Only pings may follow: a second message_start is a second
            // request, which nothing of this step may use.
            if event["type"] == "message_start" {
                self.drift(Drift::SecondRequest);
                self.kill();
                self.exit();
            }
            return;
        }
        match self.mapper.on_event(event) {
            Ok(events) => self.events.extend(events),
            Err(error) => {
                self.fail(error);
                return;
            }
        }
        if self.mapper.is_complete() {
            self.on_message_stop();
        }
    }

    fn kill(&mut self) {
        if let Some(process) = self.process.as_mut() {
            process.kill(KillReason::Stopped);
        }
    }

    fn on_message_stop(&mut self) {
        let hard = matches!(
            self.mapper.stop_reason(),
            Some(
                StopReason::MaxTokens
                    | StopReason::Refusal { .. }
                    | StopReason::ModelContextWindowExceeded
                    | StopReason::Other(_)
            )
        );
        if hard {
            // Claude Code would continue past max_tokens with a raised
            // limit, and retry a refusal: nothing after this is Quip's.
            self.report.hard_stop = true;
            self.kill();
            self.exit();
            return;
        }
        self.stop();
        for ask in std::mem::take(&mut self.held_asks) {
            self.deny(&ask);
        }
        self.close_when_answered();
    }

    /// The response is complete: the post-stop grace begins.
    fn stop(&mut self) {
        self.phase = Phase::Stopped;
        if let Some(process) = self.process.as_mut() {
            process.set_idle(self.grace);
        }
    }

    /// The response's tool calls: the streamed ones, or without a stream,
    /// those of the `assistant` frames.
    fn tool_calls(&self) -> usize {
        if self.started() {
            self.mapper.partial().tool_calls.len()
        } else {
            self.assistant
                .iter()
                .filter(|block| block["type"] == "tool_use")
                .count()
        }
    }

    fn deny(&mut self, request_id: &str) {
        if self.queue(&protocol::deny(request_id)) {
            self.report.denied += 1;
        }
    }

    /// Closes stdin once every tool call of the response is denied or held,
    /// so Claude Code finishes; until then it may still ask. Stdin closes
    /// after the queued denials are written.
    fn close_when_answered(&mut self) {
        let calls = self.tool_calls();
        if self.phase == Phase::Stopped
            && self.report.denied + self.report.held_calls >= calls
            && let Some(process) = self.process.as_mut()
        {
            process.close_stdin();
        }
    }

    /// Queues one stdin line, which the next round of [`Self::next_event`]
    /// writes; `false` once stdin is closed or the process gone.
    fn queue(&mut self, line: &[u8]) -> bool {
        self.process
            .as_mut()
            .is_some_and(|process| process.queue(line))
    }

    fn on_control(&mut self, request_id: String, request: Control) {
        match request {
            Control::CanUseTool { .. } => {
                self.report.asks += 1;
                if self.phase == Phase::Streaming && !self.started() && !self.assistant.is_empty() {
                    // Claude Code's non-streaming fallback: the response
                    // came whole, as `assistant` frames, before the asks.
                    self.stop();
                }
                if self.phase == Phase::Stopped {
                    self.deny(&request_id);
                    self.close_when_answered();
                } else {
                    self.held_asks.push(request_id);
                }
            }
            Control::Mcp { server, message } => {
                if server != MCP_SERVER {
                    self.queue(&protocol::refuse(&request_id, "no such MCP server"));
                    return;
                }
                match self.server.answer(&message) {
                    McpReply::Answer(reply) => {
                        self.queue(&protocol::mcp_response(&request_id, &reply));
                    }
                    McpReply::Held => {
                        self.report.held_calls += 1;
                        self.drift(Drift::ToolCall);
                        self.close_when_answered();
                    }
                }
            }
            Control::Other(_) => {
                self.queue(&protocol::refuse(
                    &request_id,
                    "Quip doesn't serve this request",
                ));
            }
        }
    }

    fn on_assistant(&mut self, frame: AssistantFrame) {
        if frame.error.is_some() {
            self.api_error = Some(frame);
            return;
        }
        let AssistantFrame { blocks, .. } = &frame;
        self.assistant.extend(blocks.iter().cloned());
        self.last_assistant = Some(AssistantFrame {
            blocks: Vec::new(),
            ..frame
        });
    }

    /// Starts the end of the step: the process closes stdin and exits, and
    /// [`Self::end`] waits for it.
    fn exit(&mut self) {
        if let Some(process) = self.process.take() {
            self.exiting = Some(Box::pin(process.finish()));
        }
    }

    /// Ends the step: waits for the process to exit and decides the
    /// outcome. Cancel safe: the exit in progress stays in
    /// [`Self::exiting`], so the next call goes on waiting for it.
    async fn end(&mut self) {
        self.exit();
        let exit = match self.exiting.as_mut() {
            Some(exiting) => {
                let exit = exiting.await;
                self.exiting = None;
                self.report.exit = Some(ExitReport {
                    code: exit.status.and_then(|status| status.code()),
                    killed: exit.killed,
                    peak_rss: exit.peak_rss,
                });
                Some(exit)
            }
            None => None,
        };
        let outcome = self.outcome(exit.as_ref());
        // Claude Code's records are read before the step directory goes
        // with the exit.
        if let Some(exit) = &exit {
            self.audit(exit);
        }
        drop(exit);
        let outcome = outcome.and_then(|response| match self.observe() {
            Some(error) => Err(error),
            None => Ok(response),
        });
        match outcome {
            Ok(response) => {
                self.cross_check(&response);
                self.result = Some(response);
                self.phase = Phase::Done;
            }
            Err(error) => {
                self.observe();
                self.fail(error);
            }
        }
    }

    /// Reads Claude Code's records, or its debug log, and audits them. A
    /// step with nothing to audit gets no report: one that shows no request
    /// went out, or, without request records, one that Claude Code didn't
    /// answer and end by itself.
    fn audit(&mut self, exit: &StepExit) {
        let Some(setup) = &self.audit else {
            return;
        };
        let report = match setup.mode {
            Audit::Records => {
                let path = exit.step.path().join(SESSION_DIR).join(&setup.session_file);
                let Ok(bytes) = std::fs::read(path) else {
                    return;
                };
                let records = Records::parse(&bytes, setup.written);
                let report = (!records.requests.is_empty() || self.records_due(exit))
                    .then(|| audit(&records, &setup.expectations));
                self.report.records = Some(records);
                report
            }
            Audit::DebugLog if self.requested() => match std::fs::read(exit.step.debug_file()) {
                Ok(log) => Some(scan_debug_log(&log)),
                Err(_) => return,
            },
            Audit::DebugLog => None,
        };
        self.report.audit = report;
    }

    /// Whether the step shows that a request went out: a response, an API
    /// error with its status, or Claude Code's own retry. A startup
    /// failure, Claude Code's own limits before the request, a turn it
    /// couldn't set up and a login without a credential show none.
    fn requested(&self) -> bool {
        self.started()
            || !self.assistant.is_empty()
            || self
                .api_error
                .as_ref()
                .is_some_and(|frame| frame.status.is_some())
            || self
                .outcome
                .as_ref()
                .is_some_and(|result| result.status.is_some())
            || self.report.drift.contains(&Drift::ApiRetry)
    }

    /// Whether Claude Code should have left its request records (CT
    /// §12.1): it answered with a response and exited by itself. A request
    /// that failed may leave none, and a kill, such as a hard stop's at
    /// `message_stop`, may cut off records still being written, so missing
    /// records count as Claude Code no longer writing them only here.
    fn records_due(&self, exit: &StepExit) -> bool {
        (self.started() || !self.assistant.is_empty()) && exit.killed.is_none()
    }

    /// Hands the audit and the drift to the gate, once: `Some` fails the
    /// step (CT §12.4).
    fn observe(&mut self) -> Option<ModelError> {
        let setup = self.audit.as_mut()?;
        let (gate, prepared) = setup.gate.take()?;
        let report = self.report.audit.as_ref();
        let mut error = gate.observe(&prepared, report, &self.report.drift)?;
        if report.is_some_and(|report| report.findings.contains(&Finding::ToolsChanged))
            && let Some(records) = &self.report.records
            && let Some(field) = records.tool_change(&setup.expectations)
        {
            error
                .message
                .push_str(&format!(". First tool difference in {field}."));
        }
        Some(error)
    }

    /// The step's outcome once its process has ended.
    fn outcome(&mut self, exit: Option<&StepExit>) -> Result<AssistantResponse> {
        if self.mapper.is_complete() {
            if self.mapper.stop_reason().is_none()
                && let Some(error) = self.result_error()
            {
                // The stream broke and Claude Code reported why.
                return Err(error);
            }
            return self.mapper.finish();
        }
        if !self.started() && !self.assistant.is_empty() && self.api_error.is_none() {
            // Claude Code's non-streaming fallback: the same response, as
            // complete blocks.
            self.drift(Drift::NonStreaming);
            self.synthesize()?;
            return self.mapper.finish();
        }
        if let Some(error) = self.result_error() {
            return Err(error);
        }
        let stderr = exit
            .map(|exit| {
                exit.stderr_with(
                    &Scrubber::from_env(&self.snapshot),
                    self.resolution.as_ref(),
                )
            })
            .unwrap_or_default();
        let detail = |summary: &str| {
            let stderr = stderr.trim();
            if stderr.is_empty() {
                summary.to_owned()
            } else {
                format!("{summary}: {stderr}")
            }
        };
        if self.report.init.is_none() && !self.started() {
            return Err(ModelError::transient(
                ErrorKind::Transport,
                detail("Claude Code exited before it started"),
                TransientCause::Connect,
            ));
        }
        let started = self.started();
        Err(ModelError::transient(
            if started {
                ErrorKind::UncertainResponse
            } else {
                ErrorKind::Transport
            },
            detail("Claude Code's stream ended before message_stop"),
            TransientCause::StreamTruncated,
        ))
    }

    /// The error a `result` or an `assistant` error frame reports, if any
    /// (CT §11.1); a reason Quip doesn't know is drift too.
    fn result_error(&mut self) -> Option<ModelError> {
        let scrub = self.scrub();
        let (error, unknown) = step_failure(
            &Signals {
                result: self.outcome.as_ref(),
                frame: self.api_error.as_ref(),
                rate_limit: self.report.rate_limit.as_ref(),
                started: self.started(),
                initialized: self.report.init.is_some(),
                model: &self.model,
            },
            &scrub,
        )?;
        if unknown {
            self.drift(Drift::UnknownReason);
        }
        Some(error)
    }

    /// Replays the `assistant` frames' blocks through the mapper as the
    /// stream they would have been (CT §8.1, §11.2).
    fn synthesize(&mut self) -> Result<()> {
        let last = self.last_assistant.clone().unwrap_or_default();
        let calls = self
            .assistant
            .iter()
            .any(|block| block["type"] == "tool_use");
        let stop_reason = self
            .outcome
            .as_ref()
            .and_then(|result| result.stop_reason.clone())
            .or(last.stop_reason.clone())
            .unwrap_or_else(|| if calls { "tool_use" } else { "end_turn" }.into());
        let mut events = vec![json!({"type": "message_start", "message": {
            "id": last.id, "type": "message", "role": "assistant", "model": last.model,
            "content": [], "stop_reason": null, "usage": last.usage.unwrap_or(json!({})),
        }})];
        for (index, block) in self.assistant.iter().enumerate() {
            let start = |content: Value| json!({"type": "content_block_start", "index": index, "content_block": content});
            let delta = |delta: Value| json!({"type": "content_block_delta", "index": index, "delta": delta});
            let text = |field: &str| block[field].as_str().unwrap_or_default().to_owned();
            match block["type"].as_str() {
                Some("text") => {
                    events.push(start(json!({"type": "text", "text": ""})));
                    events.push(delta(json!({"type": "text_delta", "text": text("text")})));
                }
                Some("thinking") => {
                    events.push(start(
                        json!({"type": "thinking", "thinking": "", "signature": ""}),
                    ));
                    events.push(delta(
                        json!({"type": "thinking_delta", "thinking": text("thinking")}),
                    ));
                    events.push(delta(
                        json!({"type": "signature_delta", "signature": text("signature")}),
                    ));
                }
                Some("redacted_thinking") => {
                    events.push(start(
                        json!({"type": "redacted_thinking", "data": text("data")}),
                    ));
                }
                Some("tool_use") => {
                    crate::secret_use::require_original(&text("name"))?;
                    events.push(start(json!({"type": "tool_use", "id": text("id"),
                        "name": text("name"), "input": {}})));
                    events.push(delta(json!({"type": "input_json_delta",
                        "partial_json": block["input"].to_string()})));
                }
                _ => continue,
            }
            events.push(json!({"type": "content_block_stop", "index": index}));
        }
        events.push(json!({"type": "message_delta",
            "delta": {"stop_reason": stop_reason, "stop_sequence": null}}));
        events.push(json!({"type": "message_stop"}));
        for event in &events {
            let mapped = self.mapper.on_event(event)?;
            self.events.extend(mapped);
        }
        Ok(())
    }

    /// Compares the `assistant` frames with the streamed response: the same
    /// text, and the same tool calls in the same order.
    fn cross_check(&mut self, response: &AssistantResponse) {
        if self.assistant.is_empty() || self.report.drift.contains(&Drift::NonStreaming) {
            return;
        }
        let framed: Vec<(&str, &str, &Value)> = self
            .assistant
            .iter()
            .filter(|block| block["type"] == "tool_use")
            .map(|block| {
                (
                    block["id"].as_str().unwrap_or_default(),
                    block["name"].as_str().unwrap_or_default(),
                    &block["input"],
                )
            })
            .collect();
        let streamed: Vec<(String, String, Value)> = self
            .mapper
            .partial()
            .tool_calls
            .iter()
            .map(|call| {
                let input = if crate::secret_use::protected(&call.name) {
                    response
                        .tool_calls
                        .get(call.index as usize)
                        .map_or(Value::Null, |tool| tool.arguments.clone())
                } else if call.arguments.trim().is_empty() {
                    json!({})
                } else {
                    serde_json::from_str(&call.arguments).unwrap_or(Value::Null)
                };
                (call.id.clone(), call.name.clone(), input)
            })
            .collect();
        let text: String = self
            .assistant
            .iter()
            .filter(|block| block["type"] == "text")
            .filter_map(|block| block["text"].as_str())
            .collect();
        let calls_agree = framed.len() == streamed.len()
            && framed.iter().zip(&streamed).all(
                |((id, name, input), (streamed_id, streamed_name, streamed_input))| {
                    id == streamed_id && name == streamed_name && *input == streamed_input
                },
            );
        if !calls_agree || text != response.text {
            self.drift(Drift::AssistantMismatch);
        }
    }
}

/// A failed stdout read or stdin write as a model error (CT §8.2). The
/// watchdogs fail `Transport` before any stream event and
/// `UncertainResponse` after one, with the `Timeout` cause, as the direct
/// path's idle timeout does; the caps fail `LimitExceeded`, never retried.
pub fn step_error(error: StepError, started: bool) -> ModelError {
    let kind = if started {
        ErrorKind::UncertainResponse
    } else {
        ErrorKind::Transport
    };
    match error {
        StepError::StartupTimeout(limit) => ModelError::transient(
            ErrorKind::Transport,
            format!(
                "Claude Code printed nothing within {} s of starting",
                limit.as_secs_f64()
            ),
            TransientCause::Timeout,
        ),
        StepError::IdleTimeout(limit) => ModelError::transient(
            kind,
            format!("Claude Code printed nothing for {} s", limit.as_secs_f64()),
            TransientCause::Timeout,
        ),
        StepError::LineTooLong(limit) => ModelError::new(
            ErrorKind::LimitExceeded,
            format!("Claude Code printed a line longer than {limit} bytes"),
        ),
        StepError::OutputTooLarge(limit) => ModelError::new(
            ErrorKind::LimitExceeded,
            format!("Claude Code printed more than {limit} bytes for one request"),
        ),
        StepError::Io(_) => ModelError::transient(
            kind,
            "reading from or writing to Claude Code failed",
            if started {
                TransientCause::StreamReset
            } else {
                TransientCause::Connect
            },
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watchdogs_and_caps_map_to_their_kinds() {
        let second = Duration::from_secs(1);
        for started in [false, true] {
            let startup = step_error(StepError::StartupTimeout(second), started);
            assert_eq!(startup.kind, ErrorKind::Transport);
            assert_eq!(startup.transient, Some(TransientCause::Timeout));
            let idle = step_error(StepError::IdleTimeout(second), started);
            assert_eq!(
                idle.kind,
                if started {
                    ErrorKind::UncertainResponse
                } else {
                    ErrorKind::Transport
                }
            );
            assert_eq!(idle.transient, Some(TransientCause::Timeout));
            for cap in [StepError::LineTooLong(10), StepError::OutputTooLarge(20)] {
                let error = step_error(cap, started);
                assert_eq!(error.kind, ErrorKind::LimitExceeded);
                assert_eq!(error.transient, None, "a cap is never retried");
            }
            let io = step_error(StepError::Io(std::io::ErrorKind::BrokenPipe), started);
            assert_eq!(
                io.transient,
                Some(if started {
                    TransientCause::StreamReset
                } else {
                    TransientCause::Connect
                })
            );
        }
    }
}
