//! `ModelProvider::ClaudeSession` against `quip-fake-claude` and
//! `FakeAnthropic` (CT §5.4, §7, §8.1, §8.2, §19.1; milestone T1, second
//! half).
//!
//! Each test lays out its own state, a temporary `HOME` and config dirs,
//! and a `PATH` whose `claude` is a symlink to the fake, which speaks only
//! to `FakeAnthropic` on loopback. The fake writes its side of the control
//! protocol to a log of its own: the tools it was offered, every ask, every
//! answer and whether it came after `message_stop`, and every tool it ran.

mod support;

use quip_external_config::{
    EnvView, Secret,
    claude::{
        credentials::{
            AuthPlan, BaseUrl, Billing, ClaudeEndpoint, Credential, Origin, TransportEnv,
        },
        env::EnvSource,
        knobs::EffortKnob,
        models::{ModelSource, ResolvedClaudeModel},
    },
    command::CredentialValue,
};
use quip_models::{
    AssistantPart, AssistantResponse, CompletionRequest, ErrorKind, FinishReason, ModelError,
    ModelEvent, ModelProvider, RequestMessage, ToolCall, TransientCause,
    external::http::EndpointKey,
    wire::{
        anthropic::{
            AnthropicProvider, AnthropicSettings,
            error::ProviderScrub,
            model::{ModelTraits, ThinkingDisplay},
        },
        claude_session::{
            ClaudeSessionGate, ClaudeSessionHost, ClaudeSessionProvider, ClaudeSessionSettings,
            ClaudeSessionStream, Drift, KillReason, Limits, Profile, StepReport, find_claude,
            protocol::DENY_MESSAGE,
        },
    },
};
use quip_types::{ReasoningSeal, SealFamily, SealKind, ToolDefinition};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use support::{
    fake_providers::{Body, FakeAnthropic, Scripted, SseFrame, anthropic},
    sentinel::Sentinel,
};

const MODEL: &str = "claude-opus-5-5";

/// One test's layout, as the process tests lay it out, plus the fake's
/// protocol log.
struct Rig {
    dir: tempfile::TempDir,
    _scratch: tempfile::TempDir,
    host: ClaudeSessionHost,
    /// Calibrates the fake for each model before its first step, as the
    /// daemon does.
    gate: ClaudeSessionGate,
    fake: FakeAnthropic,
    key: Sentinel,
}

impl Rig {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for sub in ["bin", "home", "user-config", "state", "xdg"] {
            std::fs::create_dir(dir.path().join(sub)).unwrap();
        }
        let scratch = tempfile::Builder::new()
            .prefix("qcs")
            .tempdir_in("/tmp")
            .unwrap();
        std::os::unix::fs::symlink(
            env!("CARGO_BIN_EXE_quip-fake-claude"),
            dir.path().join("bin/claude"),
        )
        .unwrap();
        let (host, _) = ClaudeSessionHost::open_with_scratch(
            dir.path().join("state/claude-session"),
            std::fs::canonicalize(scratch.path()).unwrap().join("root"),
        )
        .unwrap();
        let gate = ClaudeSessionGate::new(&dir.path().join("state/claude-session"), "test");
        Self {
            dir,
            _scratch: scratch,
            host,
            gate,
            fake: FakeAnthropic::start().await,
            key: Sentinel::new(),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn snapshot(&self, scenario: &str) -> EnvView {
        EnvView::from_vars([
            (
                "PATH",
                format!("{}:/usr/bin:/bin", self.path("bin").display()),
            ),
            ("HOME", self.path("home").display().to_string()),
            (
                "CLAUDE_CONFIG_DIR",
                self.path("user-config").display().to_string(),
            ),
            ("SHELL", "/bin/sh".into()),
            ("LANG", "C".into()),
            ("ANTHROPIC_BASE_URL", self.fake.base_url()),
            ("ANTHROPIC_API_KEY", self.key.as_str().to_owned()),
            ("FAKE_CLAUDE_SCENARIO", scenario.into()),
            (
                "FAKE_CLAUDE_LOG",
                self.path("fake-claude.jsonl").display().to_string(),
            ),
            (
                "FAKE_CLAUDE_PROTOCOL_LOG",
                self.path("protocol.jsonl").display().to_string(),
            ),
            ("XDG_RUNTIME_DIR", self.path("xdg").display().to_string()),
            ("CLAUDECODE", "1".into()),
            ("CLAUDE_CODE_SESSION_ID", "outer".into()),
        ])
    }

    fn settings(&self, scenario: &str) -> ClaudeSessionSettings {
        let snapshot = self.snapshot(scenario);
        let program = find_claude(&snapshot).expect("the fake is on PATH");
        let mut settings = ClaudeSessionSettings::new(
            MODEL,
            traits(),
            program,
            EndpointKey::claude_session(&self.path("user-config"), "user-config", None),
            Arc::new(snapshot),
        );
        settings.effort = Some("low".into());
        settings.started = Some("2026-12-01".into());
        settings.id = Some(format!("claude/{MODEL}"));
        settings
    }

    fn provider(&self, scenario: &str) -> ClaudeSessionProvider {
        ClaudeSessionProvider::new(self.host.clone(), self.settings(scenario))
            .with_gate(self.gate.clone())
    }

    fn provider_with(
        &self,
        scenario: &str,
        change: impl FnOnce(&mut ClaudeSessionSettings),
    ) -> ClaudeSessionProvider {
        let mut settings = self.settings(scenario);
        change(&mut settings);
        ClaudeSessionProvider::new(self.host.clone(), settings).with_gate(self.gate.clone())
    }

    /// The fake's protocol log, emptied for the next step.
    fn take_protocol(&self) -> Vec<Value> {
        let path = self.path("protocol.jsonl");
        let lines = std::fs::read_to_string(&path)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let _ = std::fs::remove_file(path);
        lines
    }

    /// The fake's run records: one per step.
    fn records(&self) -> Vec<Value> {
        std::fs::read_to_string(self.path("fake-claude.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// The instance directory and its scratch hold nothing.
    async fn no_steps_left(&self) {
        let empty = |dir: &Path| {
            std::fs::read_dir(dir)
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(true)
        };
        until("the step directory is removed", || {
            empty(self.host.instance_dir()) && empty(self.host.instance_scratch())
        })
        .await;
    }

    /// The credential is nowhere in what the step gave back.
    fn assert_private(&self, step: &Step) {
        self.key
            .assert_absent("the step's events, result and report", format!("{step:?}"));
    }
}

fn traits() -> ModelTraits {
    ModelTraits::from_table(&ResolvedClaudeModel {
        id: MODEL.into(),
        alias_of: None,
        one_m: false,
        source: ModelSource::Requested,
    })
}

async fn until(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ready() {
        assert!(Instant::now() < deadline, "never: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Whether `pid` runs: neither gone nor a zombie.
fn running(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        let state = stat
            .rsplit_once(')')
            .and_then(|(_, tail)| tail.split_whitespace().next())
            .unwrap_or("X");
        !matches!(state, "Z" | "X")
    }
    #[cfg(target_os = "macos")]
    {
        match libproc::proc_pid::pidinfo::<libproc::bsd_info::BSDInfo>(pid as i32, 0) {
            Ok(info) => info.pbi_status != 5, // SZOMB
            Err(_) => false,
        }
    }
}

/// What one step gave back.
#[derive(Debug)]
struct Step {
    events: Vec<ModelEvent>,
    result: Result<AssistantResponse, ModelError>,
    report: StepReport,
    text: String,
}

async fn drain(stream: ClaudeSessionStream) -> Step {
    drain_with(stream, None).await.0
}

/// Drains `stream`; with a `tick`, as the executor does, racing each
/// `next_event` with a timer in a biased `select!`, so that a call is
/// dropped whenever the timer fires first. The step, and how many calls
/// were dropped.
async fn drain_with(mut stream: ClaudeSessionStream, tick: Option<Duration>) -> (Step, usize) {
    let mut events = Vec::new();
    let mut failed = None;
    let mut dropped = 0;
    loop {
        let event = match tick {
            None => stream.next_event().await,
            Some(tick) => tokio::select! {
                biased;
                () = tokio::time::sleep(tick) => {
                    dropped += 1;
                    continue;
                }
                event = stream.next_event() => event,
            },
        };
        match event {
            Ok(Some(event)) => events.push(event),
            Ok(None) => break,
            Err(error) => {
                failed = Some(error);
                break;
            }
        }
    }
    assert_eq!(
        stream.next_event().await.unwrap(),
        None,
        "the error is given once"
    );
    let report = stream.report().clone();
    let text = stream.partial().text.clone();
    let result = stream.into_result();
    if let Some(error) = failed {
        assert_eq!(result.as_ref().unwrap_err(), &error);
    }
    let step = Step {
        events,
        result,
        report,
        text,
    };
    (step, dropped)
}

async fn run_step(provider: &ClaudeSessionProvider, request: CompletionRequest) -> Step {
    drain(provider.stream(request).await.unwrap()).await
}

fn tools() -> Vec<ToolDefinition> {
    ["read_file", "get_time"]
        .into_iter()
        .map(|name| ToolDefinition {
            name: name.into(),
            description: format!("The {name} tool."),
            parameters: json!({"type": "object", "properties": {"tz": {"type": "string"}}}),
        })
        .collect()
}

/// A second turn: the first answer, then the question this step sends.
fn conversation() -> CompletionRequest {
    CompletionRequest {
        messages: vec![
            RequestMessage::system("You are Quip, a coding agent."),
            RequestMessage::user("What time is it?"),
            RequestMessage::assistant("Noon.", None, Vec::new()),
            RequestMessage::user("And in Tokyo?"),
        ],
        tools: tools(),
        ..CompletionRequest::default()
    }
}

fn call(id: &str, tz: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: "get_time".into(),
        arguments: json!({"tz": tz}),
    }
}

fn message_start(id: &str) -> SseFrame {
    SseFrame::event(
        "message_start",
        json!({"type": "message_start", "message": {"id": id, "type": "message",
            "role": "assistant", "model": MODEL, "content": [], "stop_reason": null,
            "stop_sequence": null, "usage": {"input_tokens": 21, "output_tokens": 1,
                "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}}}),
    )
}

fn tool_block(index: u64, id: &str, tz: &str) -> Vec<SseFrame> {
    let input = json!({"tz": tz}).to_string();
    let (head, tail) = input.split_at(input.len() / 2);
    vec![
        SseFrame::event(
            "content_block_start",
            json!({"type": "content_block_start", "index": index,
                "content_block": {"type": "tool_use", "id": id, "name": "get_time", "input": {}}}),
        ),
        SseFrame::event(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": index,
                "delta": {"type": "input_json_delta", "partial_json": head}}),
        ),
        SseFrame::event(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": index,
                "delta": {"type": "input_json_delta", "partial_json": tail}}),
        ),
        SseFrame::event(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": index}),
        ),
    ]
}

fn text_block(index: u64, text: &str) -> Vec<SseFrame> {
    vec![
        SseFrame::event(
            "content_block_start",
            json!({"type": "content_block_start", "index": index,
                "content_block": {"type": "text", "text": ""}}),
        ),
        SseFrame::event(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": index,
                "delta": {"type": "text_delta", "text": text}}),
        ),
        SseFrame::event(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": index}),
        ),
    ]
}

fn stop(reason: &str, delay: Duration) -> [SseFrame; 2] {
    [
        SseFrame::event(
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": reason,
                "stop_sequence": null}, "usage": {"output_tokens": 30}}),
        )
        .after(delay),
        SseFrame::event("message_stop", json!({"type": "message_stop"})),
    ]
}

/// Text, then two parallel calls; `message_delta` comes `delay` after the
/// last block, so the asks arrive well before `message_stop`.
fn parallel_calls(delay: Duration) -> Scripted {
    let mut frames = vec![message_start("msg_calls")];
    frames.extend(text_block(0, "Looking both up."));
    frames.extend(tool_block(1, "toolu_tokyo", "Asia/Tokyo"));
    frames.extend(tool_block(2, "toolu_paris", "Europe/Paris"));
    frames.extend(stop("tool_use", delay));
    Scripted::sse(frames)
}

fn stopped_by(reason: &str) -> Scripted {
    let mut frames = vec![message_start("msg_stop")];
    frames.extend(text_block(0, "Partial answer"));
    frames.extend(stop(reason, Duration::ZERO));
    Scripted::sse(frames)
}

fn held() -> Scripted {
    Scripted {
        status: 200,
        headers: Vec::new(),
        body: Body::Idle,
        delay: Duration::ZERO,
    }
}

fn events_of<'a>(log: &'a [Value], event: &str) -> Vec<&'a Value> {
    log.iter().filter(|entry| entry["event"] == event).collect()
}

fn position(log: &[Value], wanted: impl Fn(&Value) -> bool) -> usize {
    log.iter().position(wanted).expect("the log has it")
}

/// A text answer streams through Claude Code: the request carries Quip's
/// system prompt, the history, the tools, the effort and the output limit;
/// the step ends at `result` and leaves nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_text_answer_streams_and_the_step_leaves_nothing() {
    let rig = Rig::new().await;
    rig.fake.push(anthropic::text(MODEL, "Nine at night."));
    let provider = rig.provider("text");
    let request = CompletionRequest {
        max_output_tokens: Some(2_000),
        ..conversation()
    };
    let step = run_step(&provider, request).await;
    rig.assert_private(&step);
    let response = step.result.as_ref().unwrap();
    assert_eq!(response.text, "Nine at night.");
    assert_eq!(response.finish_reason, FinishReason::Stop);
    assert!(response.tool_calls.is_empty());
    assert_eq!(response.usage.input, 12);
    let streamed: String = step
        .events
        .iter()
        .filter_map(|event| match event {
            ModelEvent::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(streamed, "Nine at night.");

    let report = &step.report;
    let init = report.init.as_ref().expect("system/init");
    assert_eq!(init.version.as_deref(), Some("2.1.341"));
    assert_eq!(init.api_key_source.as_deref(), Some("none"));
    assert_eq!(init.tools, ["get_time", "read_file"]);
    assert_eq!((report.asks, report.denied, report.held_calls), (0, 0, 0));
    assert_eq!(report.terminal_reason.as_deref(), Some("completed"));
    assert!(report.drift.is_empty(), "{:?}", report.drift);
    assert!(!report.hard_stop);
    let exit = report.exit.expect("the process ended");
    assert_eq!(exit.code, Some(0));
    assert_eq!(exit.killed, None);

    let requests = rig.fake.requests();
    assert_eq!(requests.len(), 1);
    let body = requests[0].json();
    assert_eq!(body["model"], MODEL);
    assert_eq!(body["max_tokens"], 2_000);
    assert_eq!(body["output_config"], json!({"effort": "low"}));
    assert_eq!(body["system"][2]["text"], "You are Quip, a coding agent.");
    // The calibrated context lines as one system message after the first,
    // and nothing after the final user message, whose last block Claude
    // Code marks for the cache.
    assert_eq!(
        body["messages"],
        json!([
            {"role": "user", "content": [{"type": "text", "text": "What time is it?"}]},
            {"role": "system", "content": "Conversation host: Quip.\n\nModel: claude-opus-5-5\n\nConversation started: 2026-12-01"},
            {"role": "assistant", "content": [{"type": "text", "text": "Noon."}]},
            {"role": "user", "content": [{"type": "text", "text": "And in Tokyo?",
                "cache_control": {"type": "ephemeral"}}]},
        ])
    );
    let audit = report.audit.as_ref().expect("the audit ran");
    assert!(audit.findings.is_empty(), "{:?}", audit.findings);
    assert_eq!(audit.requests, 1);
    assert_eq!(
        body["tools"],
        json!([
            {"name": "get_time", "description": "The get_time tool.",
             "input_schema": {"type": "object", "properties": {"tz": {"type": "string"}}}},
            {"name": "read_file", "description": "The read_file tool.",
             "input_schema": {"type": "object", "properties": {"tz": {"type": "string"}}}},
        ])
    );
    let log = rig.take_protocol();
    assert_eq!(
        events_of(&log, "tools_listed")[0]["tools"],
        json!(["get_time", "read_file"])
    );
    let pid = rig.records()[0]["pid"].as_u64().unwrap() as u32;
    assert!(!running(pid));
    rig.no_steps_left().await;

    // The same through ModelProvider.
    rig.fake.push(anthropic::text(MODEL, "Still nine."));
    let provider = ModelProvider::from(provider);
    assert_eq!(provider.model(), "claude/claude-opus-5-5");
    assert!(!provider.supports_token_counting());
    assert!(!provider.counts_unanchored());
    assert_eq!(
        provider
            .count_tokens(&conversation())
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Unsupported
    );
    assert_eq!(provider.summary_reasoning(), None);
    assert!(provider.request_output_tokens(32_768, 10_000).is_some());
    assert!(!provider.reaches_item_trigger(&conversation()));
    let private = provider.clone().without_cache_store().without_notices();
    assert!(matches!(private, ModelProvider::ClaudeSession(_)));
    let response = provider.complete(conversation()).await.unwrap();
    assert_eq!(response.text, "Still nine.");
    rig.no_steps_left().await;
}

/// Signed thinking comes back sealed to the transport's endpoint key, and
/// the next step replays it in the session, signature and all.
#[tokio::test(flavor = "multi_thread")]
async fn signed_thinking_is_sealed_to_the_transport_and_replayed() {
    let rig = Rig::new().await;
    rig.fake.push(anthropic::thinking(
        MODEL,
        "Tokyo is UTC+9.",
        "SIG-tokyo-1",
        "Nine at night.",
    ));
    let provider = rig.provider("text");
    let step = run_step(&provider, conversation()).await;
    let response = step.result.unwrap();
    assert_eq!(response.thinking, "Tokyo is UTC+9.");
    assert_eq!(response.text, "Nine at night.");
    let AssistantPart::Thinking { text, seal } = &response.parts[0] else {
        panic!("thinking first");
    };
    assert_eq!(text, "Tokyo is UTC+9.");
    let seal = seal.as_ref().expect("signed");
    assert_eq!(seal.kind, SealKind::Signature);
    assert_eq!(seal.payload, "SIG-tokyo-1");
    assert_eq!(seal.model, MODEL);
    assert_eq!(seal.endpoint, provider.endpoint_key().as_str());
    assert!(
        step.events
            .iter()
            .any(|event| matches!(event, ModelEvent::Seal(sealed) if **sealed == **seal))
    );

    rig.fake.push(anthropic::text(MODEL, "Yes."));
    let mut next = conversation();
    next.messages.push(RequestMessage::Assistant {
        parts: response.parts.clone(),
    });
    next.messages.push(RequestMessage::user("Sure?"));
    step_ok(&provider, next).await;
    let body = rig.fake.requests()[1].json();
    assert_eq!(
        body["messages"][4]["content"],
        json!([
            {"type": "thinking", "thinking": "Tokyo is UTC+9.", "signature": "SIG-tokyo-1"},
            {"type": "text", "text": "Nine at night."},
        ])
    );
    rig.no_steps_left().await;
}

async fn step_ok(provider: &ClaudeSessionProvider, request: CompletionRequest) -> Step {
    let step = run_step(provider, request).await;
    assert!(step.result.is_ok(), "{:?}", step.result);
    step
}

/// Parallel calls come back to Quip unexecuted. Claude Code asks about the
/// first right after its block, long before `message_stop`; the ask is
/// held until then and denied with `interrupt`, which ends the turn, so the
/// second is never asked about, and Claude Code ends with `aborted_tools`,
/// which is success. Nothing ran inside Claude Code.
#[tokio::test(flavor = "multi_thread")]
async fn parallel_calls_return_unexecuted_and_the_ask_is_denied_after_message_stop() {
    let rig = Rig::new().await;
    rig.fake.push(parallel_calls(Duration::from_millis(300)));
    let provider = rig.provider("text");
    let step = run_step(&provider, conversation()).await;
    rig.assert_private(&step);
    let response = step.result.as_ref().unwrap();
    assert_eq!(response.finish_reason, FinishReason::ToolCalls);
    assert_eq!(
        response.tool_calls,
        [
            call("toolu_tokyo", "Asia/Tokyo"),
            call("toolu_paris", "Europe/Paris")
        ]
    );
    let report = &step.report;
    assert_eq!((report.asks, report.denied, report.held_calls), (1, 1, 0));
    assert_eq!(report.terminal_reason.as_deref(), Some("aborted_tools"));
    assert!(report.drift.is_empty(), "{:?}", report.drift);
    assert_eq!(report.exit.unwrap().code, Some(0));
    assert_eq!(report.exit.unwrap().killed, None);

    let log = rig.take_protocol();
    let stopped = position(&log, |entry| entry["event"] == "message_stop");
    let asked = position(&log, |entry| entry["event"] == "ask");
    assert_eq!(events_of(&log, "ask").len(), 1);
    assert_eq!(log[asked]["tool_use_id"], "toolu_tokyo");
    assert_eq!(log[asked]["after_stop"], false, "asked mid-stream");
    let denies = events_of(&log, "deny");
    assert_eq!(denies.len(), 1);
    let deny = denies[0];
    assert_eq!(deny["tool_use_id"], "toolu_tokyo");
    assert_eq!(deny["after_stop"], true, "held until message_stop");
    assert_eq!(deny["interrupt"], true);
    assert_eq!(deny["message"], DENY_MESSAGE);
    assert_eq!(deny["updated_permissions"], false);
    assert_eq!(deny["subtype"], "success");
    let denied = position(&log, |entry| entry["event"] == "deny");
    let closed = position(&log, |entry| entry["event"] == "stdin_closed");
    assert!(
        asked < stopped && stopped < denied && denied < closed,
        "{log:?}"
    );
    for never in [
        "allow",
        "executed",
        "tools_call",
        "tools_call_answered",
        "continued",
    ] {
        assert!(events_of(&log, never).is_empty(), "{never}: {log:?}");
    }
    assert_eq!(rig.fake.requests().len(), 1, "no second request");
    rig.no_steps_left().await;
}

/// Asks that come only after `message_stop` are denied as they come.
#[tokio::test(flavor = "multi_thread")]
async fn asks_after_message_stop_are_denied_at_once() {
    let rig = Rig::new().await;
    rig.fake.push(parallel_calls(Duration::ZERO));
    let step = step_ok(&rig.provider("late_asks"), conversation()).await;
    assert_eq!(step.result.unwrap().tool_calls.len(), 2);
    assert_eq!((step.report.asks, step.report.denied), (1, 1));
    assert_eq!(
        step.report.terminal_reason.as_deref(),
        Some("aborted_tools")
    );
    let log = rig.take_protocol();
    let asks = events_of(&log, "ask");
    assert_eq!(asks.len(), 1);
    assert_eq!(asks[0]["after_stop"], true);
    let denies = events_of(&log, "deny");
    assert_eq!(denies.len(), 1);
    assert_eq!(denies[0]["after_stop"], true);
    assert!(events_of(&log, "executed").is_empty());
    rig.no_steps_left().await;
}

/// A `tools/call` that skipped the ask, as an allow rule would let it, is
/// held and never answered; the grace kills the group and the calls still
/// come back to Quip.
#[tokio::test(flavor = "multi_thread")]
async fn a_tool_call_that_reaches_the_mcp_server_is_never_answered() {
    let rig = Rig::new().await;
    rig.fake.push(parallel_calls(Duration::ZERO));
    let provider = rig.provider_with("mcp_tools_call", |settings| {
        settings.post_stop_grace = Duration::from_millis(300);
    });
    let step = step_ok(&provider, conversation()).await;
    assert_eq!(step.result.unwrap().tool_calls.len(), 2);
    let report = &step.report;
    assert_eq!((report.asks, report.held_calls), (0, 2));
    assert_eq!(report.drift, [Drift::ToolCall, Drift::PostStopTimeout]);
    assert_eq!(report.exit.unwrap().killed, Some(KillReason::IdleTimeout));
    let log = rig.take_protocol();
    assert_eq!(events_of(&log, "tools_call").len(), 2);
    assert!(events_of(&log, "tools_call_answered").is_empty());
    rig.no_steps_left().await;
}

/// Tool results, one an error, reach the request as the session file
/// holds them, after the signed thinking and the calls they answer.
#[tokio::test(flavor = "multi_thread")]
async fn tool_results_and_their_errors_reach_the_request() {
    let rig = Rig::new().await;
    rig.fake.push(anthropic::text(MODEL, "Tokyo is at nine."));
    let provider = rig.provider("text");
    let seal = ReasoningSeal {
        family: SealFamily::Anthropic,
        model: MODEL.into(),
        endpoint: provider.endpoint_key().as_str().into(),
        kind: SealKind::Signature,
        payload: "SIG-round-1".into(),
        item_id: None,
        summary: Vec::new(),
    };
    let request = CompletionRequest {
        messages: vec![
            RequestMessage::system("You are Quip, a coding agent."),
            RequestMessage::user("What time is it in Tokyo and Paris?"),
            RequestMessage::Assistant {
                parts: vec![
                    AssistantPart::Thinking {
                        text: "Two lookups.".into(),
                        seal: Some(Box::new(seal)),
                    },
                    AssistantPart::tool_call(call("toolu_tokyo", "Asia/Tokyo")),
                    AssistantPart::tool_call(call("toolu_paris", "Europe/Paris")),
                ],
            },
            RequestMessage::tool("toolu_tokyo", "21:00 JST"),
            RequestMessage::tool("toolu_paris", "Tool reported an error: no such zone"),
        ],
        tools: tools(),
        ..CompletionRequest::default()
    };
    step_ok(&provider, request).await;
    let body = rig.fake.requests()[0].json();
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(
        messages.len(),
        4,
        "the context lines' message after the first"
    );
    assert_eq!(messages[1]["role"], "system");
    assert_eq!(
        messages[2]["content"],
        json!([
            {"type": "thinking", "thinking": "Two lookups.", "signature": "SIG-round-1"},
            {"type": "tool_use", "id": "toolu_tokyo", "name": "get_time", "input": {"tz": "Asia/Tokyo"}},
            {"type": "tool_use", "id": "toolu_paris", "name": "get_time", "input": {"tz": "Europe/Paris"}},
        ])
    );
    let results = messages[3]["content"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["tool_use_id"], "toolu_tokyo");
    assert_eq!(results[0]["is_error"], false);
    assert_eq!(results[0]["content"][0]["text"], "21:00 JST");
    assert_eq!(results[1]["tool_use_id"], "toolu_paris");
    assert_eq!(results[1]["is_error"], true);
    rig.no_steps_left().await;
}

fn endpoint(base: &str) -> ClaudeEndpoint {
    ClaudeEndpoint {
        base_url: BaseUrl::parse(base).unwrap(),
        base_url_origin: None,
        auth: AuthPlan {
            bearer: None,
            api_key: Some(Credential {
                value: CredentialValue::Fixed(Secret::new("test-api-key-not-a-secret")),
                origin: Origin {
                    variable: "ANTHROPIC_API_KEY",
                    source: EnvSource::Shell,
                },
            }),
        },
        headers: Vec::new(),
        betas: Vec::new(),
        transport: TransportEnv::default(),
        billing: Billing::Metered,
    }
}

/// Seals name their endpoint; everything else must match.
fn unbound(events: &[ModelEvent]) -> Vec<ModelEvent> {
    events
        .iter()
        .cloned()
        .map(|event| match event {
            ModelEvent::Seal(mut seal) => {
                seal.endpoint.clear();
                ModelEvent::Seal(seal)
            }
            other => other,
        })
        .collect()
}

fn unbound_response(
    result: &Result<AssistantResponse, ModelError>,
) -> Result<AssistantResponse, ModelError> {
    result.clone().map(|mut response| {
        for part in &mut response.parts {
            if let AssistantPart::Thinking {
                seal: Some(seal), ..
            } = part
            {
                seal.endpoint.clear();
            }
        }
        response
    })
}

/// The direct path's events and result for [`conversation`].
async fn direct_step(
    direct: &AnthropicProvider,
) -> (Vec<ModelEvent>, Result<AssistantResponse, ModelError>) {
    let mut stream = direct.stream(conversation()).await.unwrap();
    let mut events = Vec::new();
    let result = loop {
        match stream.next_event().await {
            Ok(Some(event)) => events.push(event),
            Ok(None) => break stream.into_result(),
            Err(error) => break Err(error),
        }
    };
    (events, result)
}

fn direct_provider(fake: &FakeAnthropic) -> AnthropicProvider {
    let mut settings = AnthropicSettings::new(MODEL, traits());
    settings.cache = None;
    AnthropicProvider::new(endpoint(&fake.base_url()), settings).unwrap()
}

/// The same scripted response gives the same events, and the same result
/// or error, on the direct path and through Claude Code: each
/// `stream_event` goes through the direct path's mapper.
#[tokio::test(flavor = "multi_thread")]
async fn the_same_response_maps_to_the_same_events_as_the_direct_path() {
    let rig = Rig::new().await;
    let direct_fake = FakeAnthropic::start().await;
    let direct = direct_provider(&direct_fake);
    let provider = rig.provider("text");
    let responses = [
        ("text", anthropic::text(MODEL, "Nine at night in Tokyo.")),
        (
            "thinking",
            anthropic::thinking(MODEL, "UTC+9.", "SIG-same", "Nine."),
        ),
        (
            "one call",
            anthropic::tool_use(MODEL, "toolu_one", "get_time", json!({"tz": "Asia/Tokyo"})),
        ),
        ("parallel calls", parallel_calls(Duration::ZERO)),
        ("max_tokens", stopped_by("max_tokens")),
        (
            "context window",
            stopped_by("model_context_window_exceeded"),
        ),
    ];
    for (name, scripted) in responses {
        direct_fake.push(scripted.clone());
        rig.fake.push(scripted);
        let (direct_events, direct_result) = direct_step(&direct).await;
        let step = run_step(&provider, conversation()).await;
        assert_eq!(unbound(&step.events), unbound(&direct_events), "{name}");
        assert_eq!(
            unbound_response(&step.result),
            unbound_response(&direct_result),
            "{name}"
        );
        assert!(
            step.report.drift.is_empty(),
            "{name}: {:?}",
            step.report.drift
        );
    }
    assert_eq!(rig.fake.remaining(), 0);
    assert_eq!(rig.fake.requests().len(), 6, "one request per step");
    rig.no_steps_left().await;
}

/// The effort reaches the request as on the direct path: the chat's, else
/// `CLAUDE_CODE_EFFORT_LEVEL`'s, which at `auto` sends none, else the
/// model's default. `[providers.claude] thinking_display` reaches Claude
/// Code: `summarized` as on the direct path, and `omitted`, "Claude Code's
/// choice", leaves the display to Claude Code, which 2.1.341 makes
/// `updates` where the direct path sends `omitted`.
#[tokio::test(flavor = "multi_thread")]
async fn the_effort_is_the_direct_paths_and_the_display_reaches_claude_code() {
    let rig = Rig::new().await;
    let direct_fake = FakeAnthropic::start().await;
    let high = || Some(EffortKnob::Level("high".into()));
    let cases = [
        (None, high(), ThinkingDisplay::Omitted),
        (None, Some(EffortKnob::Auto), ThinkingDisplay::Summarized),
        (Some("low"), high(), ThinkingDisplay::Summarized),
        (
            Some("low"),
            Some(EffortKnob::Auto),
            ThinkingDisplay::Omitted,
        ),
        (None, None, ThinkingDisplay::Summarized),
    ];
    for (index, (effort, knob, display)) in cases.into_iter().enumerate() {
        let case = format!("{effort:?} {knob:?} {display:?}");
        let mut settings = AnthropicSettings::new(MODEL, traits());
        settings.cache = None;
        settings.effort = effort.map(str::to_owned);
        settings.effort_knob = knob.clone();
        settings.display = display;
        let direct = AnthropicProvider::new(endpoint(&direct_fake.base_url()), settings).unwrap();
        let provider = rig.provider_with("text", |settings| {
            settings.effort = effort.map(str::to_owned);
            settings.effort_knob = knob.clone();
            settings.display = display;
        });
        direct_fake.push(anthropic::text(MODEL, "Nine."));
        rig.fake.push(anthropic::text(MODEL, "Nine."));
        direct_step(&direct).await.1.unwrap();
        step_ok(&provider, conversation()).await;
        let direct_body = direct_fake.requests()[index].json();
        let body = rig.fake.requests()[index].json();
        assert_eq!(
            body["output_config"], direct_body["output_config"],
            "{case}"
        );
        assert_eq!(direct_body["thinking"]["display"], display.as_str());
        let chosen = match display {
            ThinkingDisplay::Summarized => "summarized",
            ThinkingDisplay::Omitted => "updates",
        };
        assert_eq!(body["thinking"]["display"], chosen, "{case}");
    }
    let bodies: Vec<Value> = rig
        .fake
        .requests()
        .iter()
        .map(|request| request.json())
        .collect();
    assert_eq!(bodies[0]["output_config"], json!({"effort": "high"}));
    assert_eq!(bodies[1]["output_config"], Value::Null, "auto sends none");
    assert_eq!(bodies[2]["output_config"], json!({"effort": "low"}));
    assert_eq!(bodies[3]["output_config"], json!({"effort": "low"}));
    rig.no_steps_left().await;
}

/// A stop reason after which Claude Code would continue kills the group at
/// `message_stop`: one request, mapped as on the direct path.
#[tokio::test(flavor = "multi_thread")]
async fn a_hard_stop_kills_claude_code_before_it_continues() {
    let rig = Rig::new().await;
    rig.fake.push(stopped_by("max_tokens"));
    rig.fake.push(anthropic::text(MODEL, "continued"));
    let step = run_step(&rig.provider("text"), conversation()).await;
    let error = step.result.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Truncated);
    assert_eq!(step.text, "Partial answer");
    assert!(step.report.hard_stop);
    assert_eq!(step.report.exit.unwrap().killed, Some(KillReason::Stopped));
    // The fake would continue 500 ms after message_stop.
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(rig.fake.requests().len(), 1);
    assert!(events_of(&rig.take_protocol(), "continued").is_empty());
    rig.no_steps_left().await;
}

/// A second `message_start` kills the group; the first message stands.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_message_start_keeps_the_first_message() {
    let rig = Rig::new().await;
    rig.fake.push(anthropic::text(MODEL, "First."));
    let step = step_ok(&rig.provider("second_message_start"), conversation()).await;
    assert_eq!(step.result.unwrap().text, "First.");
    assert_eq!(step.report.drift, [Drift::SecondRequest]);
    assert_eq!(step.report.exit.unwrap().killed, Some(KillReason::Stopped));
    rig.no_steps_left().await;
}

/// With no stream events, the `assistant` frames are replayed through the
/// mapper: the same response as the streamed one.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_without_stream_events_is_rebuilt_from_the_assistant_frames() {
    let rig = Rig::new().await;
    let provider = rig.provider("text");
    let fallback = rig.provider("nonstreaming_fallback");
    for scripted in [
        anthropic::thinking(MODEL, "UTC+9.", "SIG-fallback", "Nine."),
        parallel_calls(Duration::ZERO),
    ] {
        rig.fake.push(scripted.clone());
        let streamed = step_ok(&provider, conversation()).await;
        rig.fake.push(scripted);
        let rebuilt = step_ok(&fallback, conversation()).await;
        assert_eq!(rebuilt.report.drift, [Drift::NonStreaming]);
        assert_eq!(rebuilt.report.stream_events, 0);
        let (streamed, rebuilt) = (streamed.result.unwrap(), rebuilt.result.unwrap());
        assert_eq!(rebuilt.text, streamed.text);
        assert_eq!(rebuilt.thinking, streamed.thinking);
        assert_eq!(rebuilt.tool_calls, streamed.tool_calls);
        assert_eq!(rebuilt.parts, streamed.parts);
        assert_eq!(rebuilt.finish_reason, streamed.finish_reason);
    }
    rig.no_steps_left().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_secret_call_cannot_be_rebuilt_from_an_assistant_frame() {
    let rig = Rig::new().await;
    rig.fake.push(anthropic::tool_use(
        MODEL,
        "toolu_secret",
        "secret_request",
        json!({"action": {
            "operation": "latest_workflow_run",
            "repository": {"owner": "fixture", "name": "checks"}
        }}),
    ));
    let step = run_step(&rig.provider("nonstreaming_fallback"), conversation()).await;
    assert_eq!(step.report.drift, [Drift::NonStreaming]);
    let error = step.result.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Protocol);
    assert!(error.message.contains("original secret tool arguments"));
    assert!(
        !step
            .events
            .iter()
            .any(|event| matches!(event, ModelEvent::ToolCallFragment { .. }))
    );
    rig.no_steps_left().await;
}

/// The watchdogs fail `Transport` before any stream event and
/// `UncertainResponse` after one, with the `Timeout` cause; the caps fail
/// `LimitExceeded`. Each kills the group and leaves nothing.
#[tokio::test(flavor = "multi_thread")]
async fn the_watchdogs_and_caps_fail_with_the_right_kinds() {
    let rig = Rig::new().await;
    let quick = |change: fn(&mut Limits)| {
        move |settings: &mut ClaudeSessionSettings| change(&mut settings.step_limits)
    };

    let provider = rig.provider_with(
        "slow_init",
        quick(|limits| limits.startup = Duration::from_millis(300)),
    );
    let step = run_step(&provider, conversation()).await;
    let error = step.result.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Transport);
    assert_eq!(error.transient, Some(TransientCause::Timeout));
    rig.no_steps_left().await;

    rig.fake.push(held());
    let provider = rig.provider_with(
        "text",
        quick(|limits| limits.idle = Duration::from_millis(300)),
    );
    let step = run_step(&provider, conversation()).await;
    let error = step.result.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Transport, "nothing streamed yet");
    assert_eq!(error.transient, Some(TransientCause::Timeout));
    rig.no_steps_left().await;

    let mut frames = vec![message_start("msg_slow")];
    frames.extend(text_block(0, "Nine "));
    frames.push(SseFrame::event("ping", json!({"type": "ping"})).after(Duration::from_secs(30)));
    rig.fake.push(Scripted::sse(frames));
    let step = run_step(&provider, conversation()).await;
    let error = step.result.unwrap_err();
    assert_eq!(error.kind, ErrorKind::UncertainResponse, "mid-stream");
    assert_eq!(error.transient, Some(TransientCause::Timeout));
    assert_eq!(step.text, "Nine ");
    rig.no_steps_left().await;

    let provider = rig.provider_with("text", quick(|limits| limits.max_line = 64));
    let error = step_error(&provider).await;
    assert_eq!(error.kind, ErrorKind::LimitExceeded);
    assert_eq!(error.transient, None);
    rig.no_steps_left().await;

    rig.fake.push(anthropic::text(MODEL, &"word ".repeat(400)));
    let provider = rig.provider_with("text", quick(|limits| limits.max_output = 8 * 1024));
    let error = step_error(&provider).await;
    assert_eq!(error.kind, ErrorKind::LimitExceeded);
    assert_eq!(error.transient, None);
    rig.no_steps_left().await;
}

async fn step_error(provider: &ClaudeSessionProvider) -> ModelError {
    match provider.stream(conversation()).await {
        Ok(stream) => drain(stream).await.result.unwrap_err(),
        Err(error) => error,
    }
}

/// A `claude` that exits before it starts fails `Transport`, with the start
/// of its standard error, scrubbed of the snapshot's credential.
#[tokio::test(flavor = "multi_thread")]
async fn a_claude_that_exits_early_fails_with_its_scrubbed_standard_error() {
    let rig = Rig::new().await;
    let error = step_error(&rig.provider("crash_before_init")).await;
    assert_eq!(error.kind, ErrorKind::Transport);
    assert_eq!(error.transient, Some(TransientCause::Connect));
    assert!(
        error
            .message
            .starts_with("Claude Code exited before it started: fake claude: crashed"),
        "{}",
        error.message
    );

    let error = step_error(&rig.provider("stderr_secret")).await;
    assert_eq!(error.kind, ErrorKind::Transport);
    assert!(
        error.message.contains("auth failed for"),
        "{}",
        error.message
    );
    rig.key.assert_absent("the error", format!("{error:?}"));
    rig.key.assert_absent("the error", error.to_string());

    // Mid-stream, it is an uncertain response, and the partial stays.
    let mut frames = vec![message_start("msg_lost")];
    frames.extend(text_block(0, "Nine"));
    frames.extend(stop("end_turn", Duration::from_secs(5)));
    rig.fake.push(Scripted::sse(frames));
    let step = run_step(&rig.provider("exit_mid_stream"), conversation()).await;
    let error = step.result.unwrap_err();
    assert_eq!(error.kind, ErrorKind::UncertainResponse);
    assert_eq!(error.transient, Some(TransientCause::StreamTruncated));
    assert!(
        error.message.contains("lost the stream"),
        "{}",
        error.message
    );
    assert_eq!(step.text, "Nine");
    rig.no_steps_left().await;
}

/// A credential only the resolution knows, such as a gateway token in the
/// env block of Claude Code's user settings, which the snapshot doesn't
/// name, is scrubbed from every error a step reports by the resolution's
/// scrubber: Claude Code's standard error, an API error's text, and an
/// error event mid-stream. Without that scrubber the snapshot's lets it
/// through.
#[tokio::test(flavor = "multi_thread")]
async fn a_credential_only_the_resolution_knows_is_scrubbed_from_errors() {
    let rig = Rig::new().await;
    let token = Sentinel::new();
    let provider = |scenario: &str, scrubbed: bool| {
        rig.provider_with(scenario, |settings| {
            let snapshot = (*settings.snapshot)
                .clone()
                .with("FAKE_CLAUDE_ECHO", token.as_str());
            settings.snapshot = Arc::new(snapshot);
            let known = token.as_str().to_owned();
            settings.scrub = scrubbed
                .then(|| ProviderScrub::new(move |text| text.replace(&known, "<redacted>")));
        })
    };
    let api_error = || {
        anthropic::error(
            400,
            "invalid_request_error",
            &format!("the gateway refused {}", token.as_str()),
        )
    };
    let error_event = || {
        let mut frames = vec![message_start("msg_error")];
        frames.extend(text_block(0, "Nine"));
        frames.push(SseFrame::event(
            "error",
            json!({"type": "error", "error": {"type": "api_error",
                "message": format!("upstream refused {}", token.as_str())}}),
        ));
        Scripted::sse(frames)
    };
    let leaked = |error: &ModelError| {
        token
            .fragments()
            .iter()
            .any(|fragment| format!("{error:?} {error}").contains(fragment))
    };

    let error = step_error(&provider("stderr_secret", false)).await;
    assert!(leaked(&error), "the snapshot's scrubber doesn't know it");
    let error = step_error(&provider("stderr_secret", true)).await;
    assert!(
        error.message.contains("auth failed for <redacted>"),
        "{}",
        error.message
    );
    token.assert_absent("standard error", format!("{error:?} {error}"));

    // Claude Code sends a request a 400 answered once more (CT §11.2), and
    // reports the second answer.
    rig.fake.push(api_error());
    rig.fake.push(api_error());
    let step = run_step(&provider("text", false), conversation()).await;
    assert!(leaked(step.result.as_ref().unwrap_err()));
    rig.fake.push(api_error());
    rig.fake.push(api_error());
    let step = run_step(&provider("text", true), conversation()).await;
    let error = step.result.unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(
        error.message.contains("the gateway refused <redacted>"),
        "{}",
        error.message
    );
    token.assert_absent("an API error", format!("{error:?} {error}"));

    rig.fake.push(error_event());
    let step = run_step(&provider("text", false), conversation()).await;
    assert!(leaked(step.result.as_ref().unwrap_err()));
    rig.fake.push(error_event());
    let step = run_step(&provider("text", true), conversation()).await;
    let error = step.result.unwrap_err();
    assert_eq!(step.text, "Nine");
    assert!(
        error.message.contains("upstream refused <redacted>"),
        "{}",
        error.message
    );
    token.assert_absent("an error event", format!("{error:?} {error}"));
    rig.no_steps_left().await;
}

/// An API error Claude Code reports maps through the direct path's
/// classifier, by its status and type.
#[tokio::test(flavor = "multi_thread")]
async fn an_api_error_maps_as_on_the_direct_path() {
    let rig = Rig::new().await;
    let provider = rig.provider("text");
    for (scripted, kind, transient) in [
        (
            anthropic::error(529, "overloaded_error", "Overloaded"),
            ErrorKind::Backend,
            Some(TransientCause::Overloaded),
        ),
        (
            anthropic::rate_limited(7),
            ErrorKind::RateLimited,
            Some(TransientCause::RateLimited),
        ),
        (
            anthropic::error(401, "authentication_error", "invalid x-api-key"),
            ErrorKind::Authentication,
            None,
        ),
        (
            anthropic::error(500, "api_error", "Internal server error"),
            ErrorKind::Backend,
            Some(TransientCause::ServerError),
        ),
    ] {
        let status = scripted.status;
        rig.fake.push(scripted);
        let step = run_step(&provider, conversation()).await;
        rig.assert_private(&step);
        let error = step.result.unwrap_err();
        assert_eq!(error.kind, kind, "{status}: {error:?}");
        assert_eq!(error.transient, transient, "{status}");
        assert_eq!(error.status, Some(status));
        assert_eq!(step.report.terminal_reason.as_deref(), Some("api_error"));
    }
    rig.no_steps_left().await;
}

/// `system/api_retry` is drift; the step still stands.
#[tokio::test(flavor = "multi_thread")]
async fn an_api_retry_frame_is_drift() {
    let rig = Rig::new().await;
    rig.fake.push(anthropic::text(MODEL, "Nine."));
    let step = step_ok(&rig.provider("api_retry"), conversation()).await;
    assert_eq!(step.report.drift, [Drift::ApiRetry]);
    rig.no_steps_left().await;
}

/// A cancel kills the group and removes the step, mid-request; a dropped
/// stream does the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_leaves_no_process_and_no_step() {
    let rig = Rig::new().await;
    let provider = rig.provider("text");
    for cancel in [true, false] {
        let mut frames = vec![message_start("msg_cancel")];
        frames.extend(text_block(0, "Nine"));
        frames.extend(stop("end_turn", Duration::from_secs(30)));
        rig.fake.push(Scripted::sse(frames));
        let mut stream = provider.stream(conversation()).await.unwrap();
        loop {
            if let Some(ModelEvent::Text(_)) = stream.next_event().await.unwrap() {
                break;
            }
        }
        let records = rig.records();
        let pid = records.last().unwrap()["pid"].as_u64().unwrap() as u32;
        assert!(running(pid));
        if cancel {
            stream.cancel();
            assert_eq!(stream.failure().unwrap().kind, ErrorKind::Cancelled);
            assert_eq!(stream.partial().text, "Nine");
            assert_eq!(
                stream.next_event().await.unwrap_err().kind,
                ErrorKind::Cancelled
            );
            assert_eq!(stream.next_event().await.unwrap(), None);
        } else {
            drop(stream);
        }
        until("the step's claude is gone", || !running(pid)).await;
        rig.no_steps_left().await;
    }
}

/// The executor races `next_event` with its progress flush in a biased
/// `select!`, so calls are dropped mid-step, also while Claude Code takes
/// its time to exit after `result`. A dropped call loses nothing: the exit
/// is waited for, not abandoned, so the step knows how the process ended
/// and nothing was killed; the held ask's denial is written whole after
/// `message_stop`; and an early exit still says why.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_drained_beside_a_timer_loses_nothing() {
    let rig = Rig::new().await;
    let slow_exit = |settings: &mut ClaudeSessionSettings| {
        let snapshot = (*settings.snapshot)
            .clone()
            .with("FAKE_CLAUDE_EXIT_DELAY_MS", "100");
        settings.snapshot = Arc::new(snapshot);
    };
    let provider = rig.provider_with("text", slow_exit);
    let tick = Some(Duration::from_millis(2));

    rig.fake.push(anthropic::text(MODEL, "Nine at night."));
    let stream = provider.stream(conversation()).await.unwrap();
    let (step, dropped) = drain_with(stream, tick).await;
    assert!(dropped > 10, "only {dropped} calls were dropped");
    assert_eq!(step.result.as_ref().unwrap().text, "Nine at night.");
    let exit = step.report.exit.expect("the exit was waited for");
    assert_eq!((exit.code, exit.killed), (Some(0), None));
    assert!(exit.peak_rss.is_some());
    rig.take_protocol();
    rig.no_steps_left().await;

    rig.fake.push(parallel_calls(Duration::from_millis(300)));
    let stream = provider.stream(conversation()).await.unwrap();
    let (step, dropped) = drain_with(stream, tick).await;
    assert!(dropped > 10, "only {dropped} calls were dropped");
    assert_eq!(step.result.as_ref().unwrap().tool_calls.len(), 2);
    let report = &step.report;
    assert_eq!((report.asks, report.denied), (1, 1));
    assert_eq!(report.terminal_reason.as_deref(), Some("aborted_tools"));
    assert!(report.drift.is_empty(), "{:?}", report.drift);
    let exit = report.exit.expect("the exit was waited for");
    assert_eq!((exit.code, exit.killed), (Some(0), None));
    let log = rig.take_protocol();
    let denies = events_of(&log, "deny");
    assert_eq!(denies.len(), 1);
    assert_eq!(denies[0]["after_stop"], true);
    let denied = position(&log, |entry| entry["event"] == "deny");
    let closed = position(&log, |entry| entry["event"] == "stdin_closed");
    assert!(denied < closed, "{log:?}");
    rig.no_steps_left().await;

    rig.fake.push(stopped_by("max_tokens"));
    let stream = provider.stream(conversation()).await.unwrap();
    let (step, _) = drain_with(stream, tick).await;
    assert_eq!(step.result.unwrap_err().kind, ErrorKind::Truncated);
    let exit = step.report.exit.expect("the exit was waited for");
    assert_eq!(exit.killed, Some(KillReason::Stopped));
    rig.no_steps_left().await;

    let provider = rig.provider("crash_before_init");
    let stream = provider.stream(conversation()).await.unwrap();
    let (step, _) = drain_with(stream, Some(Duration::from_millis(1))).await;
    let error = step.result.unwrap_err();
    assert!(
        error
            .message
            .starts_with("Claude Code exited before it started: fake claude: crashed"),
        "{}",
        error.message
    );
    assert_eq!(
        step.report.exit.expect("the exit was waited for").code,
        Some(1)
    );
    rig.no_steps_left().await;
}

/// A first message with no context lines has nothing to resume at.
#[tokio::test(flavor = "multi_thread")]
async fn a_one_message_request_needs_the_context_lines() {
    let rig = Rig::new().await;
    // Without a gate and without context lines.
    let provider = ClaudeSessionProvider::new(rig.host.clone(), rig.settings("text"));
    let request = CompletionRequest {
        messages: vec![RequestMessage::system("Quip."), RequestMessage::user("Hi.")],
        ..CompletionRequest::default()
    };
    let error = provider.stream(request.clone()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(rig.records().is_empty(), "nothing started");

    // With the calibrated lines, the request ends with their message, a
    // block list.
    rig.fake.push(anthropic::text(MODEL, "Hello."));
    let step = step_ok(&rig.provider("text"), request).await;
    assert_eq!(step.result.unwrap().text, "Hello.");
    let body = rig.fake.requests()[0].json();
    assert_eq!(body["messages"][1]["role"], "system");
    assert_eq!(
        body["messages"][1]["content"][0]["text"],
        "Conversation host: Quip.\n\nModel: claude-opus-5-5\n\nConversation started: 2026-12-01"
    );
    assert!(step.report.audit.as_ref().unwrap().findings.is_empty());
    rig.no_steps_left().await;
}

/// The real request is Quip's projection: Quip's system prompt after
/// Claude Code's two fixed blocks, the history, the calibrated context
/// lines as one system message after the first user message, and the final
/// user message from stdin.
fn assert_projection(body: &Value) {
    let system = body["system"].as_array().expect("system blocks");
    assert_eq!(system.len(), 3, "Claude Code's two blocks, then Quip's");
    assert_eq!(system[2]["text"], "You are Quip, a coding agent.");
    let text = |text: &str| json!([{"type": "text", "text": text}]);
    let messages = body["messages"].as_array().expect("messages");
    let roles: Vec<&str> = messages
        .iter()
        .map(|message| message["role"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        roles[..4],
        ["user", "system", "assistant", "user"],
        "{roles:?}"
    );
    assert_eq!(messages[0]["content"], text("What time is it?"));
    assert_eq!(
        messages[1]["content"],
        "Conversation host: Quip.\n\nModel: claude-opus-5-5\n\nConversation started: 2026-12-01"
    );
    assert_eq!(messages[2]["content"], text("Noon."));
    let mut last = messages[3]["content"].clone();
    if let Some(block) = last[0].as_object_mut() {
        block.remove("cache_control");
    }
    assert_eq!(
        last,
        text("And in Tokyo?"),
        "the final user message, from stdin"
    );
    // The calibrated context lines are Claude Code's own: nothing follows
    // the final user message (CT §6.3, §19.3).
    assert_eq!(messages.len(), 4, "{roles:?}");
}

/// The installed Claude Code, offline and with zero tokens: the
/// calibration profile's fresh `HOME` and config dir, a dummy key and
/// `FakeAnthropic` on loopback, and on macOS `sandbox-exec` allowing only
/// loopback connections and no writes under `~/.claude`. The gate
/// calibrates it first against Quip's loopback server. It lists Quip's
/// tools from the in-process MCP server, returns parallel calls unexecuted
/// after the denial with `aborted_tools`, relays a thinking and text answer
/// whose events are the direct path's, sends Quip's projection, effort and
/// thinking display, exits by itself when drained beside a timer, and makes
/// no second request after a hard stop.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs QUIP_TEST_CLAUDE_BIN; run with --ignored"]
async fn the_real_claude_returns_calls_unexecuted() {
    let binary = std::env::var_os("QUIP_TEST_CLAUDE_BIN")
        .expect("set QUIP_TEST_CLAUDE_BIN to a Claude Code binary to run this test");
    let binary = std::fs::canonicalize(binary).unwrap();
    let rig = Rig::new().await;
    let calibration = rig.host.calibration_dirs().unwrap();
    let program = if cfg!(target_os = "macos") {
        let rules = rig.path("sandbox.sb");
        std::fs::write(
            &rules,
            format!(
                "(version 1)(allow default)(deny network-outbound)\
                 (allow network-outbound (remote ip \"localhost:*\"))\
                 (deny file-write* (subpath \"{home}/.claude\"))\
                 (deny file-write* (literal \"{home}/.claude.json\"))",
                home = std::env::var("HOME").unwrap_or_default()
            ),
        )
        .unwrap();
        let wrapper = rig.path("bin/sandboxed-claude");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nexec /usr/bin/sandbox-exec -f '{}' '{}' \"$@\"\n",
                rules.display(),
                binary.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(
            &wrapper,
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        wrapper
    } else {
        binary
    };
    let snapshot = EnvView::from_vars([
        ("PATH", "/usr/bin:/bin:/usr/sbin:/sbin"),
        ("SHELL", "/bin/sh"),
        ("LANG", "en_US.UTF-8"),
    ]);
    let mut settings = ClaudeSessionSettings::new(
        MODEL,
        traits(),
        program,
        EndpointKey::claude_session(&calibration.config_dir(), "calibration", None),
        Arc::new(snapshot),
    );
    settings.profile = Profile::Calibration {
        home: calibration.home(),
        config_dir: calibration.config_dir(),
        base_url: rig.fake.base_url(),
    };
    settings.started = Some("2026-12-01".into());
    let provider =
        ClaudeSessionProvider::new(rig.host.clone(), settings).with_gate(rig.gate.clone());

    rig.fake.push(parallel_calls(Duration::from_millis(300)));
    let step = run_step(&provider, conversation()).await;
    println!("{:?}", step.report);
    let response = step.result.unwrap();
    assert_eq!(
        response.tool_calls,
        [
            call("toolu_tokyo", "Asia/Tokyo"),
            call("toolu_paris", "Europe/Paris")
        ]
    );
    let report = &step.report;
    // One ask, mid-stream, whose denial ends the turn.
    assert_eq!((report.asks, report.denied, report.held_calls), (1, 1, 0));
    assert_eq!(report.terminal_reason.as_deref(), Some("aborted_tools"));
    assert!(report.drift.is_empty(), "{:?}", report.drift);
    let init = report.init.as_ref().unwrap();
    assert!(init.tools.iter().any(|tool| tool == "get_time"), "{init:?}");
    let requests = rig.fake.requests();
    assert_eq!(requests.len(), 1);
    let body = requests[0].json();
    let names: Vec<&str> = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["get_time", "read_file"]);
    assert_projection(&body);
    let audit = step.report.audit.as_ref().expect("the step was audited");
    assert!(audit.findings.is_empty(), "{:?}", audit.findings);

    // Claude Code relays the stream unchanged: the direct path's events.
    let direct_fake = FakeAnthropic::start().await;
    let direct = direct_provider(&direct_fake);
    let scripted = anthropic::thinking(MODEL, "UTC+9.", "SIG-real", "Nine at night.");
    direct_fake.push(scripted.clone());
    rig.fake.push(scripted);
    let (direct_events, direct_result) = direct_step(&direct).await;
    let step = run_step(&provider, conversation()).await;
    println!("{:?}", step.report);
    assert_eq!(unbound(&step.events), unbound(&direct_events));
    assert_eq!(
        unbound_response(&step.result),
        unbound_response(&direct_result)
    );
    assert_eq!(step.result.unwrap().text, "Nine at night.");
    assert_eq!(step.report.terminal_reason.as_deref(), Some("completed"));
    assert!(step.report.drift.is_empty(), "{:?}", step.report.drift);
    let body = rig.fake.requests()[1].json();
    assert_projection(&body);
    assert_eq!(body["thinking"]["display"], "summarized");
    assert_eq!(body["output_config"], json!({"effort": "medium"}));

    // The effort knob and the thinking display, as on the direct path.
    let mut settings = provider.settings().clone();
    settings.effort_knob = Some(EffortKnob::Level("high".into()));
    settings.display = ThinkingDisplay::Omitted;
    rig.fake.push(anthropic::text(MODEL, "Nine."));
    step_ok(&provider.with_settings(settings), conversation()).await;
    let body = rig.fake.requests()[2].json();
    assert_projection(&body);
    assert_eq!(
        body["thinking"]["display"], "updates",
        "Claude Code's choice"
    );
    assert_eq!(body["output_config"], json!({"effort": "high"}));

    // Drained as the executor drains it, a dropped call never abandons
    // the exit: Claude Code ends by itself and leaves no session record.
    rig.fake.push(anthropic::text(MODEL, "Nine."));
    let stream = provider.stream(conversation()).await.unwrap();
    let (step, dropped) = drain_with(stream, Some(Duration::from_millis(5))).await;
    assert!(dropped > 0);
    let exit = step.report.exit.expect("the exit was waited for");
    assert_eq!((exit.code, exit.killed), (Some(0), None));
    let sessions = std::fs::read_dir(calibration.config_dir().join("sessions"))
        .map(|entries| entries.count())
        .unwrap_or(0);
    assert_eq!(sessions, 0, "a step killed as it exited leaves its record");

    rig.fake.push(stopped_by("max_tokens"));
    rig.fake.push(anthropic::text(MODEL, "continued"));
    let step = run_step(&provider, conversation()).await;
    assert_eq!(step.result.unwrap_err().kind, ErrorKind::Truncated);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(rig.fake.requests().len(), 5, "no continuation");
    drop(calibration);
    rig.no_steps_left().await;
}
