//! Credential commands on the request path (EP §4.2.5, §4.3.4, §4.4): the
//! HTTP layer takes a command's value before each request, re-runs it once
//! after a rejection, guards every refreshed value and keeps it out of
//! errors. The commands are scripted runners; every value is a sentinel.

mod support;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use quip_external_config::{
    EnvView, Secret,
    claude::{
        credentials::{AuthPlan, BaseUrl, Credential, HELPER_ORIGIN, Origin, TransportEnv},
        env::EnvSource,
        models::{ModelSource, ResolvedClaudeModel},
    },
    command::{
        CommandCredential, CommandFailure, CommandSpec, CredentialCache, CredentialValue,
        DEFAULT_TTL, FailureKind, Runner, SystemClock,
    },
    scrub::Scrubber,
};
use quip_models::{
    CompletionRequest, ErrorKind, RequestMessage,
    external::http::{Bearer, HttpClient, HttpPlan, HttpRequest, ResponsesEndpoint, Sent},
    wire::{
        anthropic::{AnthropicProvider, AnthropicSettings, Reachability, model::ModelTraits},
        responses::{ResponsesProvider, ResponsesSettings},
    },
};
use reqwest::header::{HeaderName, HeaderValue};
use serde_json::json;
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};
use support::{
    fake_providers::{FakeAnthropic, FakeResponses, Scripted},
    sentinel::Sentinel,
};

/// A command that answers from a list, the last answer repeating, and
/// counts its runs.
struct Script {
    runs: AtomicU32,
    answers: Vec<Result<String, FailureKind>>,
    stderr: Option<String>,
    delay: Duration,
}

impl Script {
    fn new(answers: Vec<Result<String, FailureKind>>) -> Arc<Self> {
        Arc::new(Self {
            runs: AtomicU32::new(0),
            answers,
            stderr: None,
            delay: Duration::ZERO,
        })
    }

    fn runs(&self) -> u32 {
        self.runs.load(Ordering::SeqCst)
    }

    fn runner(self: &Arc<Self>) -> Arc<Runner> {
        let script = Arc::clone(self);
        Arc::new(move |_: &CommandSpec| {
            std::thread::sleep(script.delay);
            let index = script.runs.fetch_add(1, Ordering::SeqCst) as usize;
            match &script.answers[index.min(script.answers.len() - 1)] {
                Ok(value) => Ok(Secret::new(value)),
                Err(kind) => Err(CommandFailure {
                    kind: *kind,
                    attempts: 1,
                    stderr: script.stderr.clone(),
                }),
            }
        })
    }
}

fn snapshot() -> EnvView {
    EnvView::from_vars([("HOME", "/home/u"), ("PATH", "/usr/bin:/bin")])
}

fn helper(script: &Arc<Script>) -> CommandCredential {
    let spec = CommandSpec::claude_helper(
        &Secret::new("/opt/bin/get-key"),
        "user settings",
        &snapshot(),
        DEFAULT_TTL,
        &Scrubber::default(),
    )
    .unwrap();
    CredentialCache::with(Arc::new(SystemClock), script.runner()).credential(Arc::new(spec))
}

fn codex_command(script: &Arc<Script>) -> CommandCredential {
    let spec = CommandSpec::codex_auth(
        "gateway",
        &Secret::new("/opt/bin/token"),
        &[],
        PathBuf::from("/home/u/.codex"),
        Duration::from_secs(5),
        Some(Duration::from_secs(300)),
        &snapshot(),
        &Scrubber::default(),
    );
    CredentialCache::with(Arc::new(SystemClock), script.runner()).credential(Arc::new(spec))
}

fn helper_slot(command: &CommandCredential) -> Credential {
    Credential {
        value: CredentialValue::Command(command.clone()),
        origin: Origin {
            variable: HELPER_ORIGIN,
            source: EnvSource::UserSettings,
        },
    }
}

fn fixed(variable: &'static str, value: &str) -> Credential {
    Credential::fixed(
        Secret::new(value),
        Origin {
            variable,
            source: EnvSource::Shell,
        },
    )
}

fn claude_client(base: &str, auth: AuthPlan) -> HttpClient {
    HttpClient::new(HttpPlan::claude(
        BaseUrl::parse(base).unwrap(),
        auth,
        Vec::new(),
        TransportEnv::default(),
    ))
    .unwrap()
}

fn responses_client(base: &str, command: &CommandCredential) -> HttpClient {
    HttpClient::new(HttpPlan::responses(ResponsesEndpoint {
        provider_id: "gateway".into(),
        base_url: BaseUrl::parse(base).unwrap(),
        bearer: Some(Bearer {
            value: CredentialValue::Command(command.clone()),
            variable: "auth.command".into(),
            source: command.label().to_owned(),
        }),
        headers: Vec::new(),
        query: Vec::new(),
        transport: TransportEnv::default(),
        chatgpt_host: None,
    }))
    .unwrap()
}

fn request() -> HttpRequest {
    let mut request = HttpRequest::post_json("/v1/messages", br#"{"model":"m"}"#.to_vec());
    request.headers.push((
        HeaderName::from_static("anthropic-version"),
        HeaderValue::from_static("2023-06-01"),
    ));
    request
}

fn status(sent: Sent) -> u16 {
    match sent {
        Sent::Success(response) => response.status.as_u16(),
        Sent::Failure(failure) => failure.status,
    }
}

fn jwt(claims: serde_json::Value) -> String {
    let segment = |value: serde_json::Value| URL_SAFE_NO_PAD.encode(value.to_string());
    format!(
        "{}.{}.c2lnbmF0dXJl",
        segment(json!({"alg": "RS256", "typ": "JWT"})),
        segment(claims)
    )
}

#[tokio::test]
async fn a_helper_fills_the_empty_slots_and_its_value_is_reused() {
    let fake = FakeAnthropic::start().await;
    fake.push(Scripted::json(200, json!({"ok": true})));
    fake.push(Scripted::json(200, json!({"ok": true})));
    let key = Sentinel::new();
    let value = Sentinel::new();
    let script = Script::new(vec![Ok(value.as_str().to_owned())]);
    let command = helper(&script);
    let client = claude_client(
        &fake.base_url(),
        AuthPlan {
            bearer: Some(helper_slot(&command)),
            api_key: Some(fixed("ANTHROPIC_API_KEY", key.as_str())),
        },
    );
    assert_eq!(status(client.send(request()).await.unwrap()), 200);
    assert_eq!(status(client.send(request()).await.unwrap()), 200);
    assert_eq!(script.runs(), 1, "the value is reused within its TTL");
    for captured in fake.requests() {
        assert_eq!(
            captured.header("authorization"),
            Some(format!("Bearer {}", value.as_str()).as_str())
        );
        assert_eq!(captured.header("x-api-key"), Some(key.as_str()));
    }
    assert_eq!(
        client.plan().credential_label().unwrap(),
        "the Bearer token from apiKeyHelper in user settings and the API key from \
         ANTHROPIC_API_KEY from the environment"
    );

    // A helper in both slots runs once for both.
    let fake = FakeAnthropic::start().await;
    fake.push(Scripted::json(200, json!({"ok": true})));
    let script = Script::new(vec![Ok(value.as_str().to_owned())]);
    let command = helper(&script);
    let client = claude_client(
        &fake.base_url(),
        AuthPlan {
            bearer: Some(helper_slot(&command)),
            api_key: Some(helper_slot(&command)),
        },
    );
    assert_eq!(status(client.send(request()).await.unwrap()), 200);
    assert_eq!(script.runs(), 1);
    let captured = &fake.requests()[0];
    assert_eq!(captured.header("x-api-key"), Some(value.as_str()));
}

#[tokio::test]
async fn a_rejected_value_runs_the_helper_again_and_the_request_is_sent_once_more() {
    for rejected in [401, 403] {
        let fake = FakeAnthropic::start().await;
        fake.push(Scripted::json(
            rejected,
            json!({"type": "error", "error": {"type": "authentication_error", "message": "no"}}),
        ));
        fake.push(Scripted::json(200, json!({"ok": true})));
        let first = Sentinel::new();
        let second = Sentinel::new();
        let script = Script::new(vec![
            Ok(first.as_str().to_owned()),
            Ok(second.as_str().to_owned()),
        ]);
        let command = helper(&script);
        let client = claude_client(
            &fake.base_url(),
            AuthPlan {
                bearer: None,
                api_key: Some(helper_slot(&command)),
            },
        );
        assert_eq!(status(client.send(request()).await.unwrap()), 200);
        assert_eq!(script.runs(), 2);
        let requests = fake.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].header("x-api-key"), Some(first.as_str()));
        assert_eq!(requests[1].header("x-api-key"), Some(second.as_str()));
        assert_eq!(
            requests[1].body, requests[0].body,
            "the same body is resent"
        );
    }

    // Only once: a second rejection is the answer.
    let fake = FakeAnthropic::start().await;
    for _ in 0..3 {
        fake.push(Scripted::json(
            401,
            json!({"type": "error", "error": {"type": "authentication_error", "message": "no"}}),
        ));
    }
    let script = Script::new(vec![
        Ok("value-one-0123".into()),
        Ok("value-two-0123".into()),
    ]);
    let command = helper(&script);
    let client = claude_client(
        &fake.base_url(),
        AuthPlan {
            bearer: Some(helper_slot(&command)),
            api_key: None,
        },
    );
    assert_eq!(status(client.send(request()).await.unwrap()), 401);
    assert_eq!(fake.requests().len(), 2);
    assert_eq!(script.runs(), 2);

    // A fixed credential's 401 is the answer at once.
    let fake = FakeAnthropic::start().await;
    fake.push(Scripted::json(401, json!({})));
    let client = claude_client(
        &fake.base_url(),
        AuthPlan {
            bearer: Some(fixed("ANTHROPIC_AUTH_TOKEN", "fixed-token-0123")),
            api_key: None,
        },
    );
    assert_eq!(status(client.send(request()).await.unwrap()), 401);
    assert_eq!(fake.requests().len(), 1);
}

#[tokio::test]
async fn a_codex_command_runs_again_after_a_401_but_not_a_403() {
    let fake = FakeResponses::start().await;
    fake.push(Scripted::json(401, json!({"error": {"message": "no"}})));
    fake.push(Scripted::json(200, json!({"ok": true})));
    fake.push(Scripted::json(403, json!({"error": {"message": "no"}})));
    let script = Script::new(vec![
        Ok("token-one-0123".into()),
        Ok("token-two-0123".into()),
    ]);
    let command = codex_command(&script);
    let client = responses_client(&fake.base_url(), &command);
    let request = || HttpRequest::post_json("/responses", b"{}".to_vec());
    assert_eq!(status(client.send(request()).await.unwrap()), 200);
    assert_eq!(status(client.send(request()).await.unwrap()), 403);
    assert_eq!(script.runs(), 2);
    let requests = fake.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[1].header("authorization"),
        Some("Bearer token-two-0123")
    );
}

#[tokio::test]
async fn every_refreshed_value_meets_the_guards() {
    // An OAuth-shaped helper value is refused before any byte is sent,
    // also when it is the value of a re-run.
    let fake = FakeAnthropic::start().await;
    fake.push(Scripted::json(401, json!({})));
    let oauth = Sentinel::oauth_shaped();
    let script = Script::new(vec![
        Ok("first-value-0123".into()),
        Ok(oauth.as_str().to_owned()),
    ]);
    let command = helper(&script);
    let client = claude_client(
        &fake.base_url(),
        AuthPlan {
            bearer: Some(helper_slot(&command)),
            api_key: None,
        },
    );
    let error = client.send(request()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Refused);
    assert_eq!(
        error.provider_code.as_deref(),
        Some("claude.oauth_shaped_token")
    );
    assert!(
        error.message.contains("apiKeyHelper in user settings"),
        "{}",
        error.message
    );
    oauth.assert_absent("the refusal", &error.message);
    assert_eq!(
        fake.requests().len(),
        1,
        "the refreshed value is never sent"
    );
    // The next request refuses it again without running the helper.
    let error = client.send(request()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Refused);
    assert_eq!(script.runs(), 2);

    // A ChatGPT login token from a Codex command is refused.
    let fake = FakeResponses::start().await;
    let token = jwt(json!({"https://api.openai.com/auth": {"chatgpt_plan_type": "plus"}}));
    let script = Script::new(vec![Ok(token.clone())]);
    let command = codex_command(&script);
    let error = responses_client(&fake.base_url(), &command)
        .send(HttpRequest::post_json("/responses", b"{}".to_vec()))
        .await
        .unwrap_err();
    assert_eq!(error.provider_code.as_deref(), Some("codex.chatgpt_token"));
    assert!(!error.message.contains(&token));
    assert!(fake.requests().is_empty());
}

#[tokio::test]
async fn a_failing_command_fails_the_request_with_its_guidance_and_no_value() {
    let fake = FakeAnthropic::start().await;
    let script = Arc::new(Script {
        runs: AtomicU32::new(0),
        answers: vec![Err(FailureKind::Exit(1))],
        stderr: Some("vault is sealed".into()),
        delay: Duration::ZERO,
    });
    let command = helper(&script);
    let client = claude_client(
        &fake.base_url(),
        AuthPlan {
            bearer: Some(helper_slot(&command)),
            api_key: None,
        },
    );
    let error = client.send(request()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Authentication);
    assert_eq!(error.provider_code.as_deref(), Some("claude.helper_failed"));
    assert_eq!(
        error.message,
        "apiKeyHelper in user settings failed 3 times in a row (exited with status 1: vault \
         is sealed). Quip runs it again on your next message; fix the helper, or set \
         ANTHROPIC_API_KEY or ANTHROPIC_AUTH_TOKEN in this environment."
    );
    assert!(!error.is_transient());
    assert!(error.is_credential_command_failure());
    assert_eq!(script.runs(), 3, "three failures in a row end the refresh");
    assert!(fake.requests().is_empty());
    // The next message tries again.
    client.send(request()).await.unwrap_err();
    assert_eq!(script.runs(), 6);
}

#[tokio::test]
async fn command_values_are_scrubbed_and_reach_the_redactor() {
    let fake = FakeAnthropic::start().await;
    fake.push(Scripted::json(401, json!({})));
    fake.push(Scripted::json(200, json!({"ok": true})));
    let first = Sentinel::new();
    let second = Sentinel::new();
    let script = Script::new(vec![
        Ok(first.as_str().to_owned()),
        Ok(second.as_str().to_owned()),
    ]);
    let command = helper(&script);
    let client = claude_client(
        &fake.base_url(),
        AuthPlan {
            bearer: Some(helper_slot(&command)),
            api_key: None,
        },
    );
    client.send(request()).await.unwrap();
    let scrubbed = client.scrub(&format!(
        "rejected {} and {}",
        first.as_str(),
        second.as_str()
    ));
    first.assert_absent("scrubbed text", &scrubbed);
    second.assert_absent("scrubbed text", &scrubbed);
    let credentials = client.plan().redaction_credentials();
    assert_eq!(
        credentials.names().collect::<Vec<_>>(),
        ["apiKeyHelper", "apiKeyHelper"]
    );
    let debug = format!("{client:?} {credentials:?}");
    first.assert_absent("debug output", &debug);
    second.assert_absent("debug output", &debug);
}

#[tokio::test]
async fn concurrent_requests_share_one_helper_run_and_a_slow_one_is_announced() {
    let fake = FakeAnthropic::start().await;
    for _ in 0..4 {
        fake.push(Scripted::json(200, json!({"ok": true})));
    }
    let script = Arc::new(Script {
        runs: AtomicU32::new(0),
        answers: vec![Ok("shared-value-0123".into())],
        stderr: None,
        delay: Duration::from_millis(300),
    });
    let command = helper(&script);
    let notices = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&notices);
    let client = HttpClient::new(
        HttpPlan::claude(
            BaseUrl::parse(&fake.base_url()).unwrap(),
            AuthPlan {
                bearer: Some(helper_slot(&command)),
                api_key: None,
            },
            Vec::new(),
            TransportEnv::default(),
        )
        .with_wait_notice(Arc::new(move |label: &str| {
            seen.lock().unwrap().push(label.to_owned())
        }))
        .with_wait_notice_after(Duration::from_millis(50)),
    )
    .unwrap();
    let (a, b, c, d) = tokio::join!(
        client.send(request()),
        client.send(request()),
        client.send(request()),
        client.send(request()),
    );
    for sent in [a, b, c, d] {
        assert_eq!(status(sent.unwrap()), 200);
    }
    assert_eq!(script.runs(), 1);
    let notices = notices.lock().unwrap();
    assert!(!notices.is_empty());
    assert!(
        notices
            .iter()
            .all(|label| label == "apiKeyHelper in user settings")
    );
}

fn claude_provider(base: &str, command: &CommandCredential) -> AnthropicProvider {
    let model = ResolvedClaudeModel {
        id: "claude-opus-5-5".into(),
        alias_of: None,
        one_m: false,
        source: ModelSource::Requested,
    };
    let plan = HttpPlan::claude(
        BaseUrl::parse(base).unwrap(),
        AuthPlan {
            bearer: Some(helper_slot(command)),
            api_key: None,
        },
        Vec::new(),
        TransportEnv::default(),
    );
    AnthropicProvider::from_plan(
        plan,
        Vec::new(),
        AnthropicSettings::new(&model.id, ModelTraits::from_table(&model)),
    )
    .unwrap()
}

fn hello() -> CompletionRequest {
    CompletionRequest {
        messages: vec![RequestMessage::user("hi")],
        ..CompletionRequest::default()
    }
}

fn slow(value: &Sentinel, delay: Duration) -> Arc<Script> {
    Arc::new(Script {
        runs: AtomicU32::new(0),
        answers: vec![Ok(value.as_str().to_owned())],
        stderr: None,
        delay,
    })
}

/// The 5-second count and probe deadlines and the 10-second discovery
/// deadline start once the credential commands have their values: a helper
/// slower than the deadline delays the exchange but doesn't fail it.
#[tokio::test]
async fn a_slow_command_runs_before_the_count_probe_and_discovery_deadlines() {
    let delay = Duration::from_millis(5_500);
    let value = Sentinel::new();
    let answer = || Scripted::json(200, json!({"input_tokens": 7, "data": []}));
    let (counted, probed, listed, codex) = (
        FakeAnthropic::start().await,
        FakeAnthropic::start().await,
        FakeAnthropic::start().await,
        FakeResponses::start().await,
    );
    for fake in [&counted, &probed, &listed] {
        fake.push(answer());
    }
    codex.push(Scripted::json(200, json!({"data": []})));
    let scripts = [
        slow(&value, delay),
        slow(&value, delay),
        slow(&value, delay),
        slow(&value, delay),
    ];
    let started = Instant::now();
    let (count, probe, models, codex_probe) = tokio::join!(
        async {
            claude_provider(&counted.base_url(), &helper(&scripts[0]))
                .count_tokens(&hello())
                .await
        },
        async {
            claude_provider(&probed.base_url(), &helper(&scripts[1]))
                .probe()
                .await
        },
        async {
            claude_provider(&listed.base_url(), &helper(&scripts[2]))
                .discover()
                .await
        },
        async {
            let plan = HttpPlan::responses(ResponsesEndpoint {
                provider_id: "gateway".into(),
                base_url: BaseUrl::parse(&codex.base_url()).unwrap(),
                bearer: Some(Bearer {
                    value: CredentialValue::Command(codex_command(&scripts[3])),
                    variable: "auth.command".into(),
                    source: "the auth command of model_providers.gateway".into(),
                }),
                headers: Vec::new(),
                query: Vec::new(),
                transport: TransportEnv::default(),
                chatgpt_host: None,
            });
            ResponsesProvider::from_plan(plan, ResponsesSettings::new("gpt-5.5"))
                .unwrap()
                .probe()
                .await
        },
    );
    assert!(started.elapsed() >= delay);
    assert_eq!(count.unwrap().input_tokens, 7);
    assert_eq!(probe.unwrap(), Reachability::Listed(200));
    assert_eq!(models.unwrap(), Some(Vec::new()));
    assert_eq!(codex_probe.unwrap(), Reachability::Listed(200));
    for script in &scripts {
        assert_eq!(script.runs(), 1);
    }
    for fake in [&counted, &probed, &listed] {
        assert_eq!(
            fake.requests()[0].header("authorization"),
            Some(format!("Bearer {}", value.as_str()).as_str())
        );
    }
}

/// A command that runs past its own timeout fails the exchange as that
/// command, with its reason code, before any request: never as a host that
/// didn't answer.
#[tokio::test]
async fn a_command_past_its_own_timeout_is_its_failure_not_the_hosts() {
    let fake = FakeAnthropic::start().await;
    let script = Script::new(vec![Err(FailureKind::TimedOut(Duration::from_secs(60)))]);
    let provider = claude_provider(&fake.base_url(), &helper(&script));
    for error in [
        provider.probe().await.unwrap_err(),
        provider.count_tokens(&hello()).await.unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::Authentication);
        assert_eq!(error.provider_code.as_deref(), Some("claude.helper_failed"));
        assert!(
            error.message.contains("did not finish within 60 s"),
            "{}",
            error.message
        );
        assert!(
            !error.message.contains("didn't answer"),
            "{}",
            error.message
        );
        assert!(!error.is_transient());
    }
    assert!(fake.requests().is_empty());
}
