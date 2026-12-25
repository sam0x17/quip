//! The claude-session transport's hard gates against `quip-fake-claude`
//! (CT §11.1, §12; milestone T2): calibration per binary identity against
//! Quip's loopback Messages server, the version policy, every step's audit
//! of Claude Code's own request records and the drift responses, and
//! Claude Code's own failures mapped row by row.
//!
//! Each test lays out its own state and a `PATH` whose `claude` is the
//! fake. A wrapper script stands in for another binary: it sets the fake's
//! version or scenario and runs it, so even the calibration steps, which
//! pass the fake nothing of the chat's environment, see them.

mod support;

use quip_external_config::{
    EnvView, Secret,
    claude::{
        credentials::{
            AuthPlan, BaseUrl, Billing, ClaudeEndpoint, Credential, Origin, TransportEnv,
        },
        env::EnvSource,
        models::{ModelSource, ResolvedClaudeModel},
        transport::LoginKind,
    },
    command::CredentialValue,
};
use quip_models::{
    AssistantPart, CompletionRequest, ErrorKind, ImageSource, ModelError, ModelEvent,
    ModelProvider, RequestMessage, ToolCall, TransientCause, UserContent,
    external::http::EndpointKey,
    wire::{
        anthropic::{
            AnthropicProvider, AnthropicSettings, RefusalFallback, RefusalRoute, model::ModelTraits,
        },
        claude_session::{
            Audit, CALIBRATION_FAILED, CalibrationRecord, ClaudeSessionGate, ClaudeSessionHost,
            ClaudeSessionProvider, ClaudeSessionSettings, DRIFT_BLOCKED, Drift, Finding,
            GateNotice, RATE_LIMIT_FLOOR_MS, RateLimitInfo, SIGNED_OUT, StepObserver, StepReport,
            VERSION_BLOCKED, calibration_key,
        },
    },
};
use quip_types::{ReasoningSeal, SealFamily, SealKind, ToolDefinition};
use serde_json::{Value, json};
use std::{os::unix::fs::PermissionsExt, path::PathBuf, sync::Arc, time::Duration};
use support::fake_providers::{FakeAnthropic, anthropic};

const MODEL: &str = "claude-opus-5-5";

struct Rig {
    dir: tempfile::TempDir,
    _scratch: tempfile::TempDir,
    host: ClaudeSessionHost,
    gate: ClaudeSessionGate,
    fake: FakeAnthropic,
}

struct Step {
    events: Vec<ModelEvent>,
    result: Result<quip_models::AssistantResponse, ModelError>,
    report: StepReport,
    seals_stripped: bool,
}

impl Rig {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for sub in ["bin", "home", "user-config", "state"] {
            std::fs::create_dir(dir.path().join(sub)).unwrap();
        }
        let scratch = tempfile::Builder::new()
            .prefix("qcg")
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
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// A binary of its own: a script that sets `variables` and runs the
    /// fake.
    fn wrapper(&self, name: &str, variables: &[(&str, &str)]) -> PathBuf {
        let path = self.path(&format!("bin/{name}"));
        let mut script = String::from("#!/bin/sh\n");
        for (variable, value) in variables {
            script.push_str(&format!("export {variable}='{value}'\n"));
        }
        script.push_str(&format!(
            "exec '{}' \"$@\"\n",
            env!("CARGO_BIN_EXE_quip-fake-claude")
        ));
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn settings(&self, scenario: &str) -> ClaudeSessionSettings {
        let snapshot = EnvView::from_vars([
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
            ("ANTHROPIC_API_KEY", "quip-test-not-a-key".into()),
            ("FAKE_CLAUDE_SCENARIO", scenario.into()),
            (
                "FAKE_CLAUDE_LOG",
                self.path("fake-claude.jsonl").display().to_string(),
            ),
        ]);
        let mut settings = ClaudeSessionSettings::new(
            MODEL,
            traits(MODEL),
            self.path("bin/claude"),
            EndpointKey::claude_session(&self.path("user-config"), "user-config", None),
            Arc::new(snapshot),
        );
        settings.effort = Some("low".into());
        settings.started = Some("2026-12-01".into());
        settings
    }

    fn provider(&self, scenario: &str) -> ClaudeSessionProvider {
        self.provider_with(scenario, |_| {})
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

    /// The calibration records kept.
    fn records(&self) -> Vec<(PathBuf, CalibrationRecord)> {
        let directory = self.gate.store().directory().to_owned();
        let mut records: Vec<(PathBuf, CalibrationRecord)> = std::fs::read_dir(&directory)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| {
                        path.extension()
                            .is_some_and(|extension| extension == "json")
                    })
                    .map(|path| {
                        let record =
                            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                        (path, record)
                    })
                    .collect()
            })
            .unwrap_or_default();
        records.sort_by(|left, right| left.0.cmp(&right.0));
        records
    }

    /// The fake's run records of the steps that reached it with the chat's
    /// environment: calibration steps log elsewhere.
    fn runs(&self) -> Vec<Value> {
        std::fs::read_to_string(self.path("fake-claude.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

fn traits(model: &str) -> ModelTraits {
    ModelTraits::from_table(&ResolvedClaudeModel {
        id: model.into(),
        alias_of: None,
        one_m: false,
        source: ModelSource::Requested,
    })
}

fn conversation() -> CompletionRequest {
    CompletionRequest {
        messages: vec![
            RequestMessage::system("You are Quip, a coding agent."),
            RequestMessage::user("What time is it?"),
            RequestMessage::assistant("Noon.", None, Vec::new()),
            RequestMessage::user("And in Tokyo?"),
        ],
        ..CompletionRequest::default()
    }
}

async fn run(provider: &ClaudeSessionProvider) -> Step {
    run_request(provider, conversation()).await
}

async fn run_request(provider: &ClaudeSessionProvider, request: CompletionRequest) -> Step {
    let mut stream = match provider.stream(request).await {
        Ok(stream) => stream,
        Err(error) => {
            return Step {
                events: Vec::new(),
                result: Err(error),
                report: StepReport::default(),
                seals_stripped: false,
            };
        }
    };
    let mut events = Vec::new();
    while let Ok(Some(event)) = stream.next_event().await {
        events.push(event);
    }
    let report = stream.report().clone();
    let seals_stripped = stream.seals_stripped();
    Step {
        events,
        result: stream.into_result(),
        report,
        seals_stripped,
    }
}

fn refused(step: &Step, code: &str) -> String {
    let error = step.result.as_ref().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Refused, "{error:?}");
    assert_eq!(error.provider_code.as_deref(), Some(code), "{error:?}");
    assert_eq!(error.transient, None);
    error.message.clone()
}

/// The calibration key of `MODEL` under the rig's snapshot, whose shell is
/// `/bin/sh`.
fn key() -> String {
    format!("{MODEL} SHELL=/bin/sh")
}

/// The first step calibrates the binary for the model against the
/// loopback server, with zero tokens, and keeps an owner-only record per
/// binary identity; later steps, and a restarted daemon, use it; a
/// replaced binary calibrates again. The step's request carries the
/// calibrated context lines and nothing after the final user message.
#[tokio::test(flavor = "multi_thread")]
async fn calibration_is_kept_per_binary_identity() {
    let rig = Rig::new().await;
    rig.fake.push(anthropic::text(MODEL, "Nine."));
    let step = run(&rig.provider("text")).await;
    assert_eq!(step.result.unwrap().text, "Nine.");
    assert_eq!(
        rig.fake.requests().len(),
        1,
        "calibration never reached the endpoint"
    );
    let body = rig.fake.requests()[0].json();
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[1]["role"], "system");
    assert_eq!(
        messages[3]["role"], "user",
        "nothing after the final user message"
    );
    assert!(step.report.audit.as_ref().unwrap().findings.is_empty());

    let records = rig.records();
    assert_eq!(records.len(), 1);
    let (path, record) = &records[0];
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    assert_eq!(name, format!("2.1.341-{}.json", record.identity));
    assert_eq!(
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(record.passed);
    assert!(record.resend_probe);
    assert_eq!(record.quip, "test");
    assert_eq!(
        record.sdk_line.as_deref(),
        Some("You are a Claude agent, built on Anthropic's Claude Agent SDK.")
    );
    assert_eq!(
        calibration_key(MODEL, &rig.settings("text").snapshot),
        key()
    );
    let model = &record.models[&key()];
    assert!(model.passed, "{:?}", model.failures);
    assert_eq!(model.templates.objects.len(), 3);
    assert_eq!(model.thinking_type.as_deref(), Some("adaptive"));
    let calibrated_at = record.at_ms;

    rig.fake.push(anthropic::text(MODEL, "Still nine."));
    assert!(run(&rig.provider("text")).await.result.is_ok());
    let restarted = ClaudeSessionGate::new(&rig.path("state/claude-session"), "test");
    rig.fake.push(anthropic::text(MODEL, "Nine again."));
    let provider =
        ClaudeSessionProvider::new(rig.host.clone(), rig.settings("text")).with_gate(restarted);
    assert!(run(&provider).await.result.is_ok());
    assert_eq!(rig.records().len(), 1);
    assert_eq!(
        rig.records()[0].1.at_ms,
        calibrated_at,
        "not calibrated again"
    );

    // Another Quip's record isn't used.
    let other = ClaudeSessionGate::new(&rig.path("state/claude-session"), "other");
    rig.fake.push(anthropic::text(MODEL, "Nine."));
    let provider =
        ClaudeSessionProvider::new(rig.host.clone(), rig.settings("text")).with_gate(other);
    assert!(run(&provider).await.result.is_ok());

    // A replaced binary is another identity.
    let copy = rig.path("bin/claude-updated");
    std::fs::copy(env!("CARGO_BIN_EXE_quip-fake-claude"), &copy).unwrap();
    rig.fake.push(anthropic::text(MODEL, "Nine."));
    let step = run(&rig.provider_with("text", |settings| settings.program = copy)).await;
    assert!(step.result.is_ok());
    let identities: std::collections::BTreeSet<String> = rig
        .records()
        .into_iter()
        .map(|(_, record)| record.identity)
        .collect();
    assert_eq!(identities.len(), 2);
}

/// A binary that fails calibration is blocked for the model, naming the
/// failed check, and nothing reaches the endpoint, then or later.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_calibration_blocks_the_route() {
    let rig = Rig::new().await;
    let drifting = rig.wrapper(
        "claude-drifting",
        &[("FAKE_CLAUDE_SCENARIO", "system_drift")],
    );
    let provider = rig.provider_with("text", |settings| settings.program = drifting);
    let step = run(&provider).await;
    let message = refused(&step, CALIBRATION_FAILED);
    assert!(message.contains("system prompt"), "{message}");
    assert!(rig.fake.requests().is_empty());
    assert!(rig.runs().is_empty(), "no step started");
    let record = rig.records().remove(0).1;
    assert!(!record.models[&key()].passed);
    let step = run(&provider).await;
    refused(&step, CALIBRATION_FAILED);
    assert_eq!(
        rig.records()[0].1.at_ms,
        record.at_ms,
        "not calibrated again"
    );
    assert!(rig.fake.requests().is_empty());
}

/// `[1m]` (CT §9, §23 Q9): Claude Code 2.1.341 sends the model without the
/// suffix; for Opus 4.6 it adds the 1M beta and folds the context lines
/// into the first user message, which calibration catches, so the route is
/// blocked; Opus 5.5 with the suffix passes.
#[tokio::test(flavor = "multi_thread")]
async fn the_1m_window_is_calibrated_per_model() {
    let rig = Rig::new().await;
    let opus46 = rig.provider_with("text", |settings| {
        settings.model = "claude-opus-4-6".into();
        settings.traits = traits("claude-opus-4-6");
        settings.one_m = true;
    });
    assert_eq!(opus46.model_arg(), "claude-opus-4-6[1m]");
    let step = run(&opus46).await;
    let message = refused(&step, CALIBRATION_FAILED);
    assert!(message.contains("message 0"), "{message}");
    assert!(rig.fake.requests().is_empty());

    let opus55 = rig.provider_with("text", |settings| settings.one_m = true);
    assert_eq!(opus55.model_arg(), "claude-opus-5-5[1m]");
    rig.fake.push(anthropic::text(MODEL, "Nine."));
    let step = run(&opus55).await;
    assert!(step.result.is_ok(), "{:?}", step.result);
    let request = &rig.fake.requests()[0];
    assert_eq!(request.json()["model"], MODEL);
    assert!(
        !request
            .header("anthropic-beta")
            .unwrap_or_default()
            .contains("context-1m")
    );
    let args = rig.runs()[0]["args"].clone();
    assert!(
        args.as_array()
            .unwrap()
            .contains(&json!("claude-opus-5-5[1m]")),
        "{args}"
    );
}

/// Claude Code 2.1.341 adds a `<total_tokens>` budget line among the
/// context lines for Haiku 5.5 unless `CLAUDE_CODE_TOTAL_TOKENS_REMINDER`
/// is `off`, which would change message 1 of every request; steps turn it
/// off, so Haiku calibrates and its step carries only Quip's conversation.
#[tokio::test(flavor = "multi_thread")]
async fn haiku_calibrates_without_claude_codes_budget_line() {
    const HAIKU: &str = "claude-haiku-5-5";
    let rig = Rig::new().await;
    let haiku = rig.provider_with("text", |settings| {
        settings.model = HAIKU.into();
        settings.traits = traits(HAIKU);
    });
    rig.fake.push(anthropic::text(HAIKU, "Nine."));
    let step = run(&haiku).await;
    assert_eq!(step.result.unwrap().text, "Nine.");
    assert!(step.report.audit.as_ref().unwrap().findings.is_empty());
    let body = rig.fake.requests()[0].json();
    assert_eq!(body["model"], HAIKU);
    assert!(!body["messages"].to_string().contains("total_tokens"));
    let record = &rig.records()[0].1;
    assert!(record.passed, "{:?}", record.failures);
    let env = rig.runs()[0]["env"].clone();
    assert!(
        env.as_array()
            .unwrap()
            .contains(&json!("CLAUDE_CODE_TOTAL_TOKENS_REMINDER")),
        "{env}"
    );
}

/// An untested version that passes calibration runs, with one notice; one
/// older than the minimum is blocked, whether detected before or reported
/// by its first step.
#[tokio::test(flavor = "multi_thread")]
async fn the_version_policy() {
    let rig = Rig::new().await;
    let untested = rig.wrapper("claude-untested", &[("FAKE_CLAUDE_VERSION", "2.1.400")]);
    let provider = rig.provider_with("text", |settings| {
        settings.program = untested.clone();
        settings.report_notices = true;
    });
    rig.fake.push(anthropic::text(MODEL, "Nine."));
    let step = run(&provider).await;
    assert!(step.result.is_ok(), "{:?}", step.result);
    let notice = GateNotice::UntestedVersion {
        version: "2.1.400".into(),
    };
    assert_eq!(step.events[0], ModelEvent::Notice(notice.to_string()));
    assert!(notice.to_string().contains("hasn't been tested"));
    rig.fake.push(anthropic::text(MODEL, "Nine."));
    let step = run(&provider).await;
    assert!(
        !step
            .events
            .iter()
            .any(|event| matches!(event, ModelEvent::Notice(_))),
        "once per binary"
    );
    assert!(rig.gate.take_notices().is_empty());

    let old = rig.wrapper("claude-old", &[("FAKE_CLAUDE_VERSION", "2.1.200")]);
    let step = run(&rig.provider_with("text", |settings| settings.program = old)).await;
    let message = refused(&step, VERSION_BLOCKED);
    assert!(message.contains("2.1.200"), "{message}");

    let detected = rig.provider_with("text", |settings| settings.version = Some("2.1.100".into()));
    let step = run(&detected).await;
    refused(&step, VERSION_BLOCKED);
    assert_eq!(
        rig.fake.requests().len(),
        2,
        "no blocked step reached the endpoint"
    );
}

/// A Claude Code updated behind a stable path, such as a version manager's
/// shim or a wrapper script, keeps the file's identity (CT §12.3): the
/// version its step reports ends the step before its request, transient,
/// and the next step calibrates it afresh, with the untested version's
/// notice; one older than the minimum is blocked. A version detected for
/// the chat that isn't the record's calibrates it again, even out of a
/// block. Before, the new version ran on the old calibration unchecked.
#[tokio::test(flavor = "multi_thread")]
async fn a_version_changed_behind_the_same_path_calibrates_again() {
    let rig = Rig::new().await;
    let version = rig.path("version");
    std::fs::write(&version, "2.1.341").unwrap();
    let shim = rig.path("bin/claude-shim");
    std::fs::write(
        &shim,
        format!(
            "#!/bin/sh\nFAKE_CLAUDE_VERSION=$(cat '{}')\nexport FAKE_CLAUDE_VERSION\nexec '{}' \"$@\"\n",
            version.display(),
            env!("CARGO_BIN_EXE_quip-fake-claude")
        ),
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let provider = rig.provider_with("text", |settings| {
        settings.program = shim.clone();
        settings.report_notices = true;
    });
    rig.fake.push(anthropic::text(MODEL, "Nine."));
    assert!(run(&provider).await.result.is_ok());

    std::fs::write(&version, "2.1.400").unwrap();
    let step = run(&provider).await;
    assert_eq!(
        step.report.init.as_ref().unwrap().version.as_deref(),
        Some("2.1.400")
    );
    let error = step.result.unwrap_err();
    assert_eq!(
        (error.kind, error.transient),
        (ErrorKind::Transport, Some(TransientCause::Connect)),
        "{error:?}"
    );
    assert!(error.message.contains("2.1.400"), "{error:?}");
    // A request the killed step may have begun meets no scripted response.
    tokio::time::sleep(Duration::from_millis(200)).await;
    rig.fake.push(anthropic::text(MODEL, "Nine."));
    let step = run(&provider).await;
    assert!(step.result.is_ok(), "{:?}", step.result);
    assert_eq!(
        step.events[0],
        ModelEvent::Notice(
            GateNotice::UntestedVersion {
                version: "2.1.400".into()
            }
            .to_string()
        )
    );
    let records = rig.records();
    let versions: Vec<&str> = records
        .iter()
        .map(|(_, record)| record.version.as_str())
        .collect();
    assert_eq!(versions, ["2.1.341", "2.1.400"]);
    assert_eq!(records[0].1.identity, records[1].1.identity);

    // A restarted daemon takes the newest record.
    let restarted = rig.gate.store().directory().parent().unwrap().to_owned();
    let restarted = ClaudeSessionGate::new(&restarted, "test");
    let mut settings = provider.settings().clone();
    settings.report_notices = false;
    let after_restart = ClaudeSessionProvider::new(rig.host.clone(), settings).with_gate(restarted);
    rig.fake.push(anthropic::text(MODEL, "Nine."));
    assert!(run(&after_restart).await.result.is_ok());
    assert_eq!(rig.records()[1].1.at_ms, records[1].1.at_ms, "not again");

    std::fs::write(&version, "2.1.200").unwrap();
    for _ in 0..2 {
        let step = run(&provider).await;
        let message = refused(&step, VERSION_BLOCKED);
        assert!(message.contains("2.1.200"), "{message}");
    }
    std::fs::write(&version, "2.1.341").unwrap();
    refused(&run(&provider).await, VERSION_BLOCKED);
    let detected = rig.provider_with("text", |settings| {
        settings.program = shim.clone();
        settings.version = Some("2.1.341".into());
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    rig.fake.push(anthropic::text(MODEL, "Nine."));
    let step = run(&detected).await;
    assert!(step.result.is_ok(), "{:?}", step.result);
    // The path keeps its newest two records (CT §14.2).
    let versions: Vec<String> = rig
        .records()
        .into_iter()
        .map(|(_, record)| record.version)
        .collect();
    assert_eq!(versions, ["2.1.200", "2.1.341"]);
}

/// A wrapper that picks the version from the environment runs one
/// version for the calibration and another for the steps: the step that
/// sees it calibrates afresh once, and when that calibration sees the old
/// version again, steps are refused instead of calibrating again and again.
#[tokio::test(flavor = "multi_thread")]
async fn a_binary_the_calibration_cannot_reach_is_refused() {
    let rig = Rig::new().await;
    let shim = rig.path("bin/claude-picker");
    std::fs::write(
        &shim,
        format!(
            "#!/bin/sh\nif [ \"$HOME\" = '{}' ]; then export FAKE_CLAUDE_VERSION=2.1.400; fi\nexec '{}' \"$@\"\n",
            rig.path("home").display(),
            env!("CARGO_BIN_EXE_quip-fake-claude")
        ),
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let provider = rig.provider_with("text", |settings| settings.program = shim.clone());
    let error = run(&provider).await.result.unwrap_err();
    assert_eq!(error.transient, Some(TransientCause::Connect), "{error:?}");
    let first = rig.records()[0].1.at_ms;
    let message = refused(&run(&provider).await, CALIBRATION_FAILED);
    assert!(
        message.contains("2.1.341") && message.contains("2.1.400"),
        "{message}"
    );
    let again = rig.records()[0].1.at_ms;
    assert_ne!(again, first, "it calibrated afresh once");
    refused(&run(&provider).await, CALIBRATION_FAILED);
    assert_eq!(rig.records()[0].1.at_ms, again, "and not again");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_old_tools_only_block_requires_a_new_calibration_and_new_drift_stays_blocked() {
    let rig = Rig::new().await;
    let mut request = conversation();
    request.tools.push(ToolDefinition {
        name: "mcp__example__extract".into(),
        description: "Extract [{…}]".into(),
        parameters: json!({"type":"object","properties":{}}),
    });
    rig.fake.push(anthropic::text(MODEL, "Nine."));
    let step = run_request(&rig.provider("text"), request.clone()).await;
    assert!(step.result.is_ok(), "{:?}", step.result);
    assert_eq!(
        rig.fake.requests()[0].json()["tools"][0]["description"],
        "Extract [{...}]"
    );

    // Reproduce the prior disk format with the unsuccessful verdict.
    let (path, mut old) = rig.records().pop().unwrap();
    old.passed = false;
    old.failures = vec!["tools changed".into()];
    old.at_ms = 1;
    std::fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();
    let restart = |scenario| {
        ClaudeSessionProvider::new(rig.host.clone(), rig.settings(scenario)).with_gate(
            ClaudeSessionGate::new(&rig.path("state/claude-session"), "test"),
        )
    };
    rig.fake.push(anthropic::text(MODEL, "Fresh."));
    let step = run_request(&restart("text"), request.clone()).await;
    assert_eq!(step.result.unwrap().text, "Fresh.");
    assert!(step.report.audit.unwrap().findings.is_empty());
    let fresh = rig.records().pop().unwrap().1;
    assert!(fresh.passed && fresh.resend_probe && fresh.at_ms > old.at_ms);
    assert_eq!(rig.fake.requests().len(), 2);

    rig.fake.push(anthropic::text(MODEL, "Changed."));
    let drift = run_request(&restart("tool_drift"), request.clone()).await;
    let message = refused(&drift, DRIFT_BLOCKED);
    assert!(message.contains("tool description"), "{message}");
    assert!(!message.contains("Unexpected instructions"));
    assert!(!message.contains("extract"));
    assert_eq!(rig.records()[0].1.failures, ["tools changed"]);
    assert_eq!(
        drift.report.audit.unwrap().findings,
        [Finding::ToolsChanged]
    );
    refused(
        &run_request(&restart("text"), request).await,
        CALIBRATION_FAILED,
    );
    assert_eq!(rig.fake.requests().len(), 3);
}

/// A conversation Claude Code changed fails the step for a retry and
/// recalibrates the model; a clean step after that resets the allowance;
/// a second change in a row blocks the binary, kept on disk.
#[tokio::test(flavor = "multi_thread")]
async fn a_changed_conversation_recalibrates_once_then_blocks() {
    let rig = Rig::new().await;
    let drift = || rig.provider("digest_drift");
    rig.fake.push(anthropic::text(MODEL, "Nine."));
    let step = run(&drift()).await;
    let error = step.result.as_ref().unwrap_err();
    assert_eq!(error.kind, ErrorKind::UncertainResponse);
    assert_eq!(error.transient, Some(TransientCause::ProviderFinishError));
    let findings = &step.report.audit.as_ref().unwrap().findings;
    assert_eq!(findings, &[Finding::MessagesChanged(Some(0))]);
    let first = rig.records()[0].1.at_ms;

    rig.fake.push(anthropic::text(MODEL, "Nine."));
    let step = run(&rig.provider("text")).await;
    assert!(step.result.is_ok(), "{:?}", step.result);
    assert_ne!(rig.records()[0].1.at_ms, first, "calibrated again");

    rig.fake.push(anthropic::text(MODEL, "Nine."));
    let step = run(&drift()).await;
    assert_eq!(
        step.result.unwrap_err().transient,
        Some(TransientCause::ProviderFinishError),
        "after a clean step, another retry"
    );
    rig.fake.push(anthropic::text(MODEL, "Nine."));
    let step = run(&drift()).await;
    let message = refused(&step, DRIFT_BLOCKED);
    assert!(
        message.contains("changed the conversation it sent"),
        "{message}"
    );
    let requests = rig.fake.requests().len();
    let step = run(&rig.provider("text")).await;
    refused(&step, CALIBRATION_FAILED);
    assert_eq!(rig.fake.requests().len(), requests);
    assert!(!rig.records()[0].1.passed, "kept on disk");
    let restarted = ClaudeSessionGate::new(&rig.path("state/claude-session"), "test");
    let provider =
        ClaudeSessionProvider::new(rig.host.clone(), rig.settings("text")).with_gate(restarted);
    refused(&run(&provider).await, CALIBRATION_FAILED);
}

/// Steps that see the same change at once share one recalibration (CT
/// §12.4): each was prepared from the same calibration, so each goes again
/// and none blocks the binary; with the change gone, both retries pass.
/// Before, the second step's change blocked the binary for good.
#[tokio::test(flavor = "multi_thread")]
async fn steps_that_see_a_change_at_once_share_one_recalibration() {
    let rig = Rig::new().await;
    let marker = rig.path("drifting");
    let flaky = rig.path("bin/claude-flaky");
    std::fs::write(
        &flaky,
        format!(
            "#!/bin/sh\nif [ -e '{}' ]; then export FAKE_CLAUDE_SCENARIO=digest_drift; fi\nexec '{}' \"$@\"\n",
            marker.display(),
            env!("CARGO_BIN_EXE_quip-fake-claude")
        ),
    )
    .unwrap();
    std::fs::set_permissions(&flaky, std::fs::Permissions::from_mode(0o755)).unwrap();
    let provider = rig.provider_with("text", |settings| settings.program = flaky.clone());
    rig.fake.push(anthropic::text(MODEL, "Nine."));
    assert!(run(&provider).await.result.is_ok());
    let calibrated = rig.records()[0].1.at_ms;

    std::fs::write(&marker, b"").unwrap();
    for _ in 0..2 {
        rig.fake.push(anthropic::text(MODEL, "Nine."));
    }
    let (first, second) = tokio::join!(run(&provider), run(&provider));
    for step in [&first, &second] {
        let error = step.result.as_ref().unwrap_err();
        assert_eq!(
            (error.kind, error.transient),
            (
                ErrorKind::UncertainResponse,
                Some(TransientCause::ProviderFinishError)
            ),
            "{error:?}"
        );
    }

    std::fs::remove_file(&marker).unwrap();
    for _ in 0..2 {
        rig.fake.push(anthropic::text(MODEL, "Nine."));
    }
    let (first, second) = tokio::join!(run(&provider), run(&provider));
    assert!(first.result.is_ok(), "{:?}", first.result);
    assert!(second.result.is_ok(), "{:?}", second.result);
    let record = rig.records().remove(0).1;
    assert!(record.passed, "{:?}", record.failures);
    assert_ne!(record.at_ms, calibrated, "calibrated again");
}

/// Templates are kept per shell (CT §12.2): Claude Code's `environment`
/// line names the snapshot's shell, so chats whose snapshots name different
/// shells each calibrate once, and no step of either fails for the other's
/// line. Before, each switch failed a complete step and recalibrated.
#[tokio::test(flavor = "multi_thread")]
async fn each_shell_gets_templates_of_its_own() {
    let rig = Rig::new().await;
    let sh = rig.provider("text");
    let bash = rig.provider_with("text", |settings| {
        settings.snapshot = Arc::new((*settings.snapshot).clone().with("SHELL", "/bin/bash"));
    });
    for provider in [&sh, &bash, &bash, &sh, &sh, &bash] {
        rig.fake.push(anthropic::text(MODEL, "Nine."));
        let step = run(provider).await;
        assert!(step.result.is_ok(), "{:?}", step.result);
        assert_eq!(step.report.audit.unwrap().findings, []);
    }
    assert_eq!(rig.fake.requests().len(), 6, "no step paid twice");
    let record = rig.records().remove(0).1;
    let mut keys: Vec<&String> = record.models.keys().collect();
    keys.sort();
    assert_eq!(keys, [&format!("{MODEL} SHELL=/bin/bash"), &key()]);
    for model in record.models.values() {
        assert!(model.passed, "{:?}", model.failures);
    }
    let shells: Vec<&Value> = record
        .models
        .values()
        .map(|model| &model.templates.objects[0]["snapshot"]["shell"])
        .collect();
    assert_eq!(shells, [&json!("bash"), &json!("sh")]);
}

/// A changed system prompt or tool list is a purity failure: blocked at
/// once.
#[tokio::test(flavor = "multi_thread")]
async fn a_changed_system_prompt_blocks_at_once() {
    let rig = Rig::new().await;
    rig.fake.push(anthropic::text(MODEL, "Nine."));
    let step = run(&rig.provider("system_drift")).await;
    let message = refused(&step, DRIFT_BLOCKED);
    assert!(message.contains("system prompt changed"), "{message}");
    assert_eq!(
        step.report.audit.as_ref().unwrap().findings,
        [Finding::SystemChanged]
    );
    refused(&run(&rig.provider("text")).await, CALIBRATION_FAILED);
}

/// A step without tools, as for a chat saved with `--no-tools`: Quip's MCP
/// server lists none, Claude Code sends no `tools`, and a shape record
/// without the key is no changed tool list, so the binary is not blocked
/// for every chat.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_without_tools_passes_the_audit_whatever_the_shape_records() {
    let rig = Rig::new().await;
    for scenario in ["text", "untooled_shape"] {
        rig.fake.push(anthropic::text(MODEL, "Noon."));
        let step = run(&rig.provider(scenario)).await;
        assert!(step.result.is_ok(), "{scenario}: {:?}", step.result);
        assert_eq!(step.report.audit.unwrap().findings, [], "{scenario}");
    }
    for request in rig.fake.requests() {
        assert!(request.json().get("tools").is_none());
    }
    assert!(rig.records()[0].1.passed);
}

/// The Claude gateway fallback's runtime side, reduced to one route: every
/// refused request goes to the claude-session step it holds.
struct ToSession(ModelProvider);

impl RefusalFallback for ToSession {
    fn served_before(&self) -> bool {
        false
    }

    fn served(&self) {}

    fn refused(&self, _host: &str) -> Option<RefusalRoute> {
        Some(RefusalRoute {
            provider: self.0.clone(),
            permit: None,
            answered: Box::new(Vec::new),
        })
    }
}

/// A custom Claude endpoint at `base`, with an API key, as a gateway's
/// chats send to it directly.
fn gateway_endpoint(base: &str) -> ClaudeEndpoint {
    ClaudeEndpoint {
        base_url: BaseUrl::parse(base).unwrap(),
        base_url_origin: None,
        auth: AuthPlan {
            bearer: None,
            api_key: Some(Credential {
                value: CredentialValue::Fixed(Secret::new("quip-test-not-a-key")),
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

/// A gateway that refuses Quip's direct requests hands the refused request
/// to the claude-session step as the executor built it, so the step lists
/// the chat's saved tool selection to Claude Code: the same tools the
/// gateway was sent, and none for a chat saved with `--no-tools`. The
/// step's audit expects that list, and a tool-less step passes it whether
/// Claude Code's shape leaves the tools out or not, so the fallback never
/// blocks the binary for every chat.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_gateway_request_runs_the_session_step_with_the_chats_tools() {
    let rig = Rig::new().await;
    let gateway = FakeAnthropic::start().await;
    let mut tooled = conversation();
    tooled.tools = vec![ToolDefinition {
        name: "read".into(),
        description: "Read a file.".into(),
        parameters: json!({"type": "object", "properties": {"path": {"type": "string"}},
            "required": ["path"]}),
    }];
    let names = |body: Value| {
        body.get("tools").map(|tools| {
            tools
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["name"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        })
    };
    for (scenario, request, expected) in [
        ("text", conversation(), None),
        ("untooled_shape", conversation(), None),
        ("text", tooled, Some(vec!["read".to_owned()])),
    ] {
        let api = AnthropicProvider::new(
            gateway_endpoint(&gateway.base_url()),
            AnthropicSettings::new(MODEL, traits(MODEL)),
        )
        .unwrap();
        assert!(ModelProvider::from(api.clone()).preserves_tool_argument_json());
        let direct = ModelProvider::from(api.with_fallback(Arc::new(ToSession(
            ModelProvider::from(rig.provider(scenario)),
        ))));
        assert!(!direct.preserves_tool_argument_json());
        // A body that names Claude Code is a refusal at once.
        gateway.push(anthropic::error(
            503,
            "api_error",
            "This gateway serves Claude Code only",
        ));
        rig.fake.push(anthropic::text(MODEL, "Noon."));
        let mut stream = direct.stream(request).await.unwrap();
        while stream.next_event().await.unwrap().is_some() {}
        assert_eq!(stream.into_result().unwrap().text, "Noon.", "{scenario}");
        let refused = gateway.requests().last().unwrap().json();
        assert_eq!(names(refused), expected, "{scenario}");
        let sent = rig.fake.requests().last().unwrap().json();
        assert_eq!(names(sent), expected, "{scenario}");
    }
    // No step's audit found a changed tool list: the binary still serves
    // the next step.
    rig.fake.push(anthropic::text(MODEL, "Noon."));
    let step = run(&rig.provider("untooled_shape")).await;
    assert!(step.result.is_ok(), "{:?}", step.result);
    assert_eq!(step.report.audit.unwrap().findings, []);
    assert!(rig.records()[0].1.passed);
}

/// Claude Code's hidden resends (CT §11.2) are found in its records, or in
/// its debug log: a strip after a 400 naming a signature strips the chat's
/// seals and keeps the reply; another 400's resend keeps the reply with a
/// drift notice.
#[tokio::test(flavor = "multi_thread")]
async fn hidden_resends_are_detected() {
    let rig = Rig::new().await;
    let signature = || {
        anthropic::error(
            400,
            "invalid_request_error",
            "messages.1.content.0: Invalid `signature` in `thinking` block",
        )
    };
    rig.fake.push(signature());
    rig.fake.push(anthropic::text(MODEL, "Nine."));
    let step = run(&rig.provider("text")).await;
    assert_eq!(step.result.as_ref().unwrap().text, "Nine.");
    assert!(step.seals_stripped);
    assert_eq!(
        step.report.audit.as_ref().unwrap().findings,
        [Finding::ThinkingStripped, Finding::ExtraRequests(2)]
    );
    assert!(rig.gate.take_notices().is_empty(), "a strip is no notice");

    rig.fake.push(anthropic::error(
        400,
        "invalid_request_error",
        "messages.0: something else",
    ));
    rig.fake.push(anthropic::text(MODEL, "Nine."));
    let step = run(&rig.provider("text")).await;
    assert!(step.result.is_ok());
    assert!(!step.seals_stripped);
    let notices = rig.gate.take_notices();
    assert_eq!(
        notices,
        [GateNotice::Drift {
            version: "2.1.341".into(),
            kind: "a hidden resend".into()
        }]
    );

    let debug_log = rig.provider_with("text", |settings| settings.audit = Audit::DebugLog);
    rig.fake.push(signature());
    rig.fake.push(anthropic::text(MODEL, "Nine."));
    let step = run(&debug_log).await;
    assert!(step.result.is_ok());
    assert!(step.seals_stripped, "from the debug log");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changed_model_on_resend_blocks_the_answer_and_further_steps() {
    let rig = Rig::new().await;
    rig.fake.push(anthropic::error(
        400,
        "invalid_request_error",
        "invalid signature",
    ));
    rig.fake.push(anthropic::text(MODEL, "Nine."));
    let step = run(&rig.provider("resend_model_drift")).await;
    let message = refused(&step, DRIFT_BLOCKED);
    assert!(message.contains("model changed"), "{message}");
    assert!(!message.contains("unexpected-model"));
    assert_eq!(
        step.report.audit.unwrap().findings,
        [
            Finding::ParamsChanged("model"),
            Finding::ThinkingStripped,
            Finding::ExtraRequests(2),
        ]
    );
    refused(&run(&rig.provider("text")).await, CALIBRATION_FAILED);
    assert_eq!(rig.fake.requests().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changed_model_during_the_resend_probe_fails_calibration() {
    let rig = Rig::new().await;
    let drifting = rig.wrapper(
        "claude-resend",
        &[("FAKE_CLAUDE_SCENARIO", "resend_model_drift")],
    );
    let provider = rig.provider_with("text", |settings| settings.program = drifting);
    let message = refused(&run(&provider).await, CALIBRATION_FAILED);
    assert!(message.contains("resend probe: model changed"), "{message}");
    assert!(rig.fake.requests().is_empty());
    assert!(!rig.records()[0].1.models[&key()].passed);
}

/// Without request records the step stands, with a notice, and the binary
/// falls back to the debug-log audit until it calibrates again.
#[tokio::test(flavor = "multi_thread")]
async fn missing_records_fall_back_to_the_debug_log() {
    let rig = Rig::new().await;
    rig.fake.push(anthropic::text(MODEL, "Nine."));
    let step = run(&rig.provider("missing_records")).await;
    assert!(step.result.is_ok(), "{:?}", step.result);
    assert_eq!(
        rig.gate.take_notices(),
        [GateNotice::RecordsMissing {
            version: "2.1.341".into()
        }]
    );
    rig.fake.push(anthropic::text(MODEL, "Nine."));
    let step = run(&rig.provider("text")).await;
    assert!(step.result.is_ok());
    let args = rig.runs()[1]["args"].clone();
    assert!(
        args.as_array().unwrap().contains(&json!("--debug-file")),
        "{args}"
    );
    assert_eq!(step.report.audit.as_ref().unwrap().requests, 1);
}

/// The debug-log fallback lasts until the recheck: then a step reads its
/// records again, and one that has them ends the fallback.
#[tokio::test(flavor = "multi_thread")]
async fn the_records_are_read_again_after_the_fallback() {
    let rig = Rig::new().await;
    let _ = rig.gate.clone().with_records_recheck(Duration::ZERO);
    rig.fake.push(anthropic::text(MODEL, "Nine."));
    assert!(run(&rig.provider("missing_records")).await.result.is_ok());
    for _ in 0..2 {
        rig.fake.push(anthropic::text(MODEL, "Nine."));
        let step = run(&rig.provider("text")).await;
        assert!(step.result.is_ok(), "{:?}", step.result);
        let audit = step.report.audit.unwrap();
        assert_eq!(audit.source, Audit::Records);
        assert_eq!(audit.findings, []);
    }
    assert!(rig.runs().iter().all(|run| {
        !run["args"]
            .as_array()
            .unwrap()
            .contains(&json!("--debug-file"))
    }));
}

/// A step with nothing to audit leaves the binary on its records (CT
/// §12.4): no request went out for a startup failure, Claude Code's
/// blocking limit or a turn it couldn't set up, and a hard stop's kill may
/// cut off records still being written. A changed system prompt after
/// them still blocks at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_with_nothing_to_audit_keeps_the_records_audit() {
    let rig = Rig::new().await;
    for scenario in ["blocking_limit", "startup_failure", "turn_setup_failed"] {
        let step = run(&rig.provider(scenario)).await;
        assert!(step.result.is_err(), "{scenario}");
        assert!(step.report.records.is_some(), "{scenario}");
        assert_eq!(step.report.audit, None, "{scenario}: nothing to audit");
    }
    rig.fake
        .push(anthropic::stopped(MODEL, "Partial answer", "max_tokens"));
    let step = run(&rig.provider("deferred_records")).await;
    assert_eq!(step.result.as_ref().unwrap_err().kind, ErrorKind::Truncated);
    assert!(step.report.hard_stop);
    assert!(
        step.report.records.as_ref().unwrap().requests.is_empty(),
        "the kill cut them off"
    );
    assert_eq!(step.report.audit, None);
    assert!(
        !rig.gate
            .take_notices()
            .iter()
            .any(|notice| matches!(notice, GateNotice::RecordsMissing { .. }))
    );

    // Kept until Claude Code ends by itself, they are audited.
    rig.fake.push(anthropic::text(MODEL, "Nine."));
    let step = run(&rig.provider("deferred_records")).await;
    assert!(step.result.is_ok(), "{:?}", step.result);
    assert_eq!(step.report.audit.unwrap().findings, []);

    rig.fake.push(anthropic::text(MODEL, "Nine."));
    let step = run(&rig.provider("system_drift")).await;
    refused(&step, DRIFT_BLOCKED);
    assert!(rig.runs().iter().all(|run| {
        !run["args"]
            .as_array()
            .unwrap()
            .contains(&json!("--debug-file"))
    }));
}

/// Claude Code's own failures (CT §11.1), row by row.
#[tokio::test(flavor = "multi_thread")]
async fn claude_codes_failures_map_to_their_rows() {
    let rig = Rig::new().await;
    let failed = |step: Step| step.result.unwrap_err();

    let error = failed(run(&rig.provider("startup_failure")).await);
    assert_eq!(error.kind, ErrorKind::Transport);
    assert_eq!(error.transient, Some(TransientCause::Connect));
    assert_eq!(
        error.provider_code.as_deref(),
        Some("resume_target_not_found")
    );
    assert!(
        !error.message.contains(&*rig.path("").to_string_lossy()),
        "{error:?}"
    );

    assert_eq!(
        failed(run(&rig.provider("blocking_limit")).await).kind,
        ErrorKind::ContextOverflow
    );
    let step = run(&rig.provider("turn_setup_failed")).await;
    assert!(step.report.drift.contains(&Drift::UnknownReason));
    let error = failed(step);
    assert_eq!((error.kind, error.transient), (ErrorKind::Transport, None));
    assert_eq!(error.provider_code.as_deref(), Some("turn_setup_failed"));
    assert!(rig.gate.take_notices().iter().any(|notice| matches!(
        notice, GateNotice::Drift { kind, .. } if kind.contains("error reason")
    )));

    rig.fake.push(anthropic::error(
        401,
        "authentication_error",
        "invalid x-api-key",
    ));
    let error = failed(run(&rig.provider("text")).await);
    assert_eq!(error.kind, ErrorKind::Authentication);
    assert_eq!(error.message, SIGNED_OUT);

    rig.fake.push(anthropic::error(
        404,
        "not_found_error",
        "model: claude-opus-5-5",
    ));
    let error = failed(run(&rig.provider("text")).await);
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert_eq!(
        error.message,
        "claude-opus-5-5 isn't available to your Claude Code login."
    );

    rig.fake
        .push(anthropic::error(429, "rate_limit_error", "slow down"));
    let error = failed(run(&rig.provider("text")).await);
    assert_eq!(error.kind, ErrorKind::RateLimited);
    assert_eq!(error.retry_after_ms, Some(RATE_LIMIT_FLOOR_MS));

    rig.fake.push(anthropic::error(
        429,
        "rate_limit_error",
        "You have reached your usage limit",
    ));
    assert_eq!(
        failed(run(&rig.provider("text")).await).kind,
        ErrorKind::QuotaExhausted
    );
    rig.fake
        .push(anthropic::error(429, "rate_limit_error", "slow down"));
    let error = failed(run(&rig.provider("rate_limit_rejected")).await);
    assert_eq!(error.kind, ErrorKind::QuotaExhausted);
    assert_eq!(error.resets_at, Some(1_797_012_000_000));

    rig.fake.push(anthropic::text(MODEL, "Nine."));
    let step = run(&rig.provider("rate_limit_warning")).await;
    let limit = step.report.rate_limit.clone().unwrap();
    assert_eq!(limit.status.as_deref(), Some("allowed_warning"));
    assert_eq!(limit.utilization, Some(80));
    assert!(step.result.is_ok());

    rig.fake
        .push(anthropic::error(413, "request_too_large", "too large"));
    assert_eq!(
        failed(run(&rig.provider("text")).await).kind,
        ErrorKind::LimitExceeded
    );
    for _ in 0..2 {
        rig.fake.push(anthropic::error(
            400,
            "invalid_request_error",
            "prompt is too long: 250000 tokens > 200000 maximum",
        ));
    }
    assert_eq!(
        failed(run(&rig.provider("text")).await).kind,
        ErrorKind::ContextOverflow
    );
}

/// A route's observer hears each `rate_limit_event` and a signed-out step
/// (CT §3.1, §11.3): the notice it returns for a warning streams as the
/// step's notice, a step whose events reach no one tells it so, a
/// rejection still fails as `QuotaExhausted` with its reset, and a refused
/// login tells it to ask `claude auth status` again.
#[tokio::test(flavor = "multi_thread")]
async fn the_observer_hears_rate_limits_and_a_signed_out_step() {
    /// A heard event's status, window and reset, and whether the step
    /// shows a notice.
    type Heard = (Option<String>, Option<String>, Option<u64>, bool);
    #[derive(Default)]
    struct Recorder {
        limits: std::sync::Mutex<Vec<Heard>>,
        signed_out: std::sync::atomic::AtomicUsize,
    }
    impl StepObserver for Recorder {
        fn rate_limit(&self, info: &RateLimitInfo, notify: bool) -> Option<String> {
            self.limits.lock().unwrap().push((
                info.status.clone(),
                info.window.clone(),
                info.resets_at_ms,
                notify,
            ));
            (notify && info.status.as_deref() == Some("allowed_warning"))
                .then(|| "Claude usage is high.".to_owned())
        }
        fn signed_out(&self) {
            self.signed_out
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let rig = Rig::new().await;
    let recorder = Arc::new(Recorder::default());
    let observed = |scenario: &str| {
        let observer: Arc<dyn StepObserver> = recorder.clone();
        rig.provider_with(scenario, |settings| {
            settings.observer = Some(observer);
            settings.report_notices = true;
        })
    };
    let notice = |step: &Step| {
        step.events.iter().any(
            |event| matches!(event, ModelEvent::Notice(text) if text == "Claude usage is high."),
        )
    };

    // A summary's step, as `ModelProvider::without_notices` makes it, hears
    // the warning without showing it.
    rig.fake.push(anthropic::text(MODEL, "Nine."));
    let quiet = ModelProvider::from(observed("rate_limit_warning")).without_notices();
    let ModelProvider::ClaudeSession(quiet) = quiet else {
        panic!("expected a claude-session provider");
    };
    let step = run(&quiet).await;
    assert!(step.result.is_ok());
    assert!(!notice(&step), "{:?}", step.events);
    let heard = std::mem::take(&mut *recorder.limits.lock().unwrap());
    assert_eq!(
        heard,
        [(
            Some("allowed_warning".to_owned()),
            Some("five_hour".to_owned()),
            Some(1_797_012_000_000),
            false
        )]
    );

    rig.fake.push(anthropic::text(MODEL, "Nine."));
    let step = run(&observed("rate_limit_warning")).await;
    assert!(step.result.is_ok());
    assert!(notice(&step), "{:?}", step.events);

    rig.fake
        .push(anthropic::error(429, "rate_limit_error", "slow down"));
    let error = run(&observed("rate_limit_rejected"))
        .await
        .result
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::QuotaExhausted);
    assert_eq!(error.resets_at, Some(1_797_012_000_000));
    assert_eq!(
        *recorder.limits.lock().unwrap(),
        [
            (
                Some("allowed_warning".to_owned()),
                Some("five_hour".to_owned()),
                Some(1_797_012_000_000),
                true
            ),
            (
                Some("rejected".to_owned()),
                Some("five_hour".to_owned()),
                Some(1_797_012_000_000),
                true
            ),
        ]
    );
    assert_eq!(
        recorder
            .signed_out
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );

    rig.fake.push(anthropic::error(
        401,
        "authentication_error",
        "invalid x-api-key",
    ));
    let error = run(&observed("text")).await.result.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Authentication);
    assert_eq!(
        error.provider_code.as_deref(),
        Some("authentication_failed")
    );
    assert_eq!(
        recorder
            .signed_out
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );

    // A refused setup token says to replace it, and `claude auth status`
    // couldn't tell, so the observer doesn't hear it as signed out.
    rig.fake.push(anthropic::error(
        401,
        "authentication_error",
        "invalid bearer token",
    ));
    let observer: Arc<dyn StepObserver> = recorder.clone();
    let token = rig.provider_with("text", |settings| {
        settings.observer = Some(observer);
        settings.login_kind = Some(LoginKind::SetupToken);
    });
    let error = run(&token).await.result.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Authentication);
    assert_eq!(
        error.provider_code.as_deref(),
        Some("claude.session_token_refused")
    );
    assert!(error.message.contains("claude setup-token"), "{error:?}");
    assert_eq!(
        recorder
            .signed_out
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

/// Seals of another model are left out (CT §6.2), so the strip-and-resend
/// never fires for them.
#[tokio::test(flavor = "multi_thread")]
async fn only_seals_of_the_endpoint_and_model_are_replayed() {
    let rig = Rig::new().await;
    let provider = rig.provider("text");
    let seal = |model: &str, payload: &str| {
        Some(Box::new(ReasoningSeal {
            family: SealFamily::Anthropic,
            model: model.into(),
            endpoint: provider.endpoint_key().as_str().into(),
            kind: SealKind::Signature,
            payload: payload.into(),
            item_id: None,
            summary: Vec::new(),
        }))
    };
    let mut request = conversation();
    request.messages[2] = RequestMessage::Assistant {
        parts: vec![
            AssistantPart::Thinking {
                text: "other model".into(),
                seal: seal("claude-sonnet-5", "SIG-OTHER"),
            },
            AssistantPart::Thinking {
                text: "this model".into(),
                seal: seal(MODEL, "SIG-SAME"),
            },
            AssistantPart::text("Noon."),
        ],
    };
    rig.fake.push(anthropic::text(MODEL, "Nine."));
    let step = run_request(&provider, request).await;
    assert!(step.result.is_ok(), "{:?}", step.result);
    let body = rig.fake.requests()[0].json();
    assert_eq!(
        body["messages"][2]["content"],
        json!([
            {"type": "thinking", "thinking": "this model", "signature": "SIG-SAME"},
            {"type": "text", "text": "Noon."},
        ])
    );
}

/// Numbers reach Claude Code through `JSON.parse` (CT §12.1): a tool call's
/// integer beyond 2^53 and a tool schema's integral float and `u64::MAX`
/// are sent as JavaScript holds them, which the file says and the audit
/// expects, so no step fails for them. Before, the digest of the call's
/// message never matched, the step was retried after a recalibration and
/// the binary then blocked, and the schema blocked it at once.
#[tokio::test(flavor = "multi_thread")]
async fn numbers_are_audited_as_claude_code_holds_them() {
    let rig = Rig::new().await;
    let mut request = conversation();
    request.messages[2] = RequestMessage::Assistant {
        parts: vec![
            AssistantPart::text("Checking."),
            AssistantPart::tool_call(ToolCall {
                id: "toolu_01".into(),
                name: "changes".into(),
                arguments: json!({"since_ns": 1_765_400_000_000_000_001_u64, "scale": 1.0}),
            }),
        ],
    };
    request.messages.insert(
        3,
        RequestMessage::Tool {
            call_id: "toolu_01".into(),
            content: "none".into(),
            images: Vec::new(),
            image_frame: None,
        },
    );
    request.tools = vec![ToolDefinition {
        name: "changes".into(),
        description: "What changed since a time.".into(),
        parameters: json!({"type": "object", "properties": {"since_ns":
            {"type": "integer", "minimum": 0.0, "maximum": u64::MAX}}}),
    }];
    for _ in 0..2 {
        rig.fake.push(anthropic::text(MODEL, "Nothing."));
        let step = run_request(&rig.provider("text"), request.clone()).await;
        assert!(step.result.is_ok(), "{:?}", step.result);
        assert_eq!(step.report.audit.unwrap().findings, []);
    }
    let body = rig.fake.requests()[0].json();
    assert_eq!(
        body["messages"][2]["content"][1]["input"],
        json!({"since_ns": 1_765_400_000_000_000_000_u64, "scale": 1})
    );
    assert_eq!(
        body["tools"][0]["input_schema"]["properties"]["since_ns"]["minimum"],
        json!(0)
    );
    assert!(rig.records()[0].1.passed);
}

/// A tool with a top-level `oneOf`, as Quip's `read` has: Claude Code
/// 2.1.341 would move it into the description, which the audit took for a
/// changed tool list and blocked the binary at the first step of every
/// chat. The step lists it as the Messages API takes it, so Claude Code
/// sends it unchanged and the audit is clean.
#[tokio::test(flavor = "multi_thread")]
async fn a_tool_with_a_top_level_one_of_reaches_claude_code_as_the_api_takes_it() {
    let rig = Rig::new().await;
    let mut request = conversation();
    request.tools = vec![ToolDefinition {
        name: "read".into(),
        description: "Read a file or a blob.".into(),
        parameters: json!({"type": "object", "properties": {
            "path": {"type": "string"}, "blob": {"type": "string"}},
            "additionalProperties": false, "oneOf": [
                {"required": ["path"], "not": {"required": ["blob"]}},
                {"required": ["blob"], "not": {"required": ["path"]}}]}),
    }];
    for _ in 0..2 {
        rig.fake.push(anthropic::text(MODEL, "Noon there too."));
        let step = run_request(&rig.provider("text"), request.clone()).await;
        assert!(step.result.is_ok(), "{:?}", step.result);
        assert_eq!(step.report.audit.unwrap().findings, []);
    }
    let body = rig.fake.requests()[0].json();
    let tool = &body["tools"][0];
    assert!(tool["input_schema"].get("oneOf").is_none(), "{tool}");
    assert_eq!(
        tool["description"],
        "Input constraint: Provide parameters for exactly one of: (path) or (blob).\n\n\
         Read a file or a blob."
    );
    assert!(rig.records()[0].1.passed);
}

/// A final user message with an image goes from the file (CT §6.4):
/// Claude Code 2.1.341 would add a text block naming where it kept a typed
/// image, so the request is the file's message, and the audit agrees.
#[tokio::test(flavor = "multi_thread")]
async fn a_final_message_with_an_image_is_sent_from_the_file() {
    let rig = Rig::new().await;
    let png = vec![0x89, b'P', b'N', b'G'];
    let mut request = conversation();
    request.messages[3] = RequestMessage::User {
        content: vec![
            UserContent::Text("And this one?".into()),
            UserContent::Image(ImageSource::Inline {
                media_type: "image/png".into(),
                bytes: png,
            }),
        ],
    };
    rig.fake.push(anthropic::text(MODEL, "A clock."));
    let step = run_request(&rig.provider("text"), request).await;
    assert_eq!(step.result.unwrap().text, "A clock.");
    let body = rig.fake.requests()[0].json();
    let last = body["messages"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(last["role"], "user");
    let blocks = last["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 2, "{last}");
    assert_eq!(blocks[0]["text"], "And this one?");
    assert_eq!(blocks[1]["type"], "image");
    assert_eq!(blocks[1]["source"]["data"], "iVBORw==");
    assert!(step.report.audit.as_ref().unwrap().findings.is_empty());
}
