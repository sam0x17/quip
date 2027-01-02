//! Automatic retry of transient model failures. Backoffs run on an injected
//! clock that records each requested delay, except in one test of the default
//! sleep; loopback HTTP keeps real time.

use super::*;
use quip_agent::executor::{RETRY_CANCELLED_REASON, RetryClock, RetryPolicy};
use std::{collections::VecDeque, future::Future, pin::Pin};

/// Records each backoff. Without `release` a sleep returns at once; with it a
/// sleep waits until the test releases it.
#[derive(Default)]
pub(super) struct TestClock {
    delays: Mutex<Vec<u64>>,
    entered: Notify,
    release: Option<Notify>,
}

impl TestClock {
    fn held() -> Arc<Self> {
        Arc::new(Self {
            release: Some(Notify::new()),
            ..Self::default()
        })
    }

    fn delays(&self) -> Vec<u64> {
        self.delays.lock().unwrap().clone()
    }
}

impl RetryClock for TestClock {
    fn sleep(&self, delay: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.delays
            .lock()
            .unwrap()
            .push(u64::try_from(delay.as_millis()).unwrap());
        self.entered.notify_one();
        Box::pin(async move {
            if let Some(release) = &self.release {
                release.notified().await;
            }
        })
    }
}

pub(super) fn enable_retry(fixture: &mut Fixture, clock: Arc<TestClock>) {
    fixture.executor.retry_policy = Some(Arc::new(|| RetryPolicy::BASELINE));
    fixture.executor.retry_clock = Some(clock);
}

pub(super) fn unavailable() -> Reply {
    Reply {
        bytes: br#"{"error":{"message":"Try again shortly.","type":"server_error"}}"#.to_vec(),
        hold_open: false,
        status: 503,
    }
}

fn unauthorized() -> Reply {
    Reply {
        bytes: br#"{"error":{"message":"Invalid API key.","type":"authentication_error"}}"#
            .to_vec(),
        hold_open: false,
        status: 401,
    }
}

/// A stream that ends cleanly without its completion marker.
fn cut_short(value: Value) -> Reply {
    Reply {
        bytes: delta(value, Value::Null),
        hold_open: false,
        status: 200,
    }
}

/// A tokenizer reply that counts three tokens.
fn counted() -> Reply {
    Reply {
        bytes: json!({"count":3,"tokens":[1,2,3],"max_model_len":262_144})
            .to_string()
            .into_bytes(),
        hold_open: false,
        status: 200,
    }
}

/// oMLX's refusal of a model that does not fit in the memory free now, as
/// on December 11, 2026 while a source update built beside it.
pub(super) fn memory_refusal() -> Reply {
    Reply {
        bytes: br#"{"error":{"message":"Model 'qwen' (60.68GB) does not fit under the dynamic memory ceiling (35.73GB). Close other apps to free RAM.","type":"server_error"}}"#.to_vec(),
        hold_open: false,
        status: 507,
    }
}

/// The fake server's endpoint, counting tokens on the same server first.
fn counting(server: &FakeServer) -> EndpointConfig {
    server
        .endpoint
        .clone()
        .with_tokenizer_endpoint(&format!("http://{}/tokenize", server.address))
        .unwrap()
}

/// The fake server returns raw tokenizer bodies. Validate the clock on
/// each attempt before comparing the prompt across a retry delay.
fn assert_repeated_count(counts: &mut [Value]) {
    for count in &mut *counts {
        quip_test_support::http::check_request_clock(count);
    }
    for retry in &counts[1..] {
        assert_eq!(retry, &counts[0], "the same count was requested");
    }
}

/// A stream that reports a context overflow after some text.
fn overflow_after(text: &str) -> Reply {
    Reply {
        bytes: [
            delta(json!({ "content": text }), Value::Null),
            br#"data: {"error":{"code":"context_length_exceeded","message":"Fixture context capacity exceeded"}}"#.to_vec(),
            b"\n\n".to_vec(),
        ]
        .concat(),
        hold_open: false,
        status: 200,
    }
}

fn prefill_abort(mut bytes: Vec<u8>) -> Reply {
    bytes.extend_from_slice(b"event: error\ndata: ");
    bytes.extend_from_slice(
        br#"{"error":{"code":"prefill_memory_aborted","message":"Memory guard stopped prefill"}}"#,
    );
    bytes.extend_from_slice(b"\n\n");
    Reply {
        bytes,
        hold_open: false,
        status: 200,
    }
}

/// Failed attempts kept as history, oldest first.
fn attempts(fixture: &Fixture) -> Vec<(Vec<ContentBlock>, Value, Option<AttemptFailure>)> {
    fixture
        .history()
        .into_iter()
        .filter_map(|node| match node.payload {
            NodePayload::InterruptedAssistant {
                content,
                partial_response,
                failure,
                ..
            } => Some((content, partial_response, failure)),
            _ => None,
        })
        .collect()
}

fn failures(fixture: &Fixture) -> Vec<Option<(Option<TransientCause>, Option<u32>)>> {
    attempts(fixture)
        .into_iter()
        .map(|(_, _, failure)| failure.map(|failure| (failure.cause, failure.retry_attempt)))
        .collect()
}

fn answers(fixture: &Fixture, text: &str) -> usize {
    fixture
        .history()
        .iter()
        .filter(|node| matches!(&node.payload, NodePayload::Message(message) if message.role == Role::Assistant && message.content == [ContentBlock::text(text)]))
        .count()
}

fn checkpoints(fixture: &Fixture) -> usize {
    fixture
        .history()
        .iter()
        .filter(|node| matches!(node.payload, NodePayload::Compaction { .. }))
        .count()
}

/// How long one execution may take before a test calls it hung. A backoff
/// on [`TestClock`] returns at once, and the tests that expect one check the
/// delays the clock recorded: that, not this bound, shows that no backoff
/// was waited out in real time. On a loaded machine an execution of a few
/// milliseconds has taken over 10 seconds.
const HANG: Duration = Duration::from_secs(60);

async fn run(fixture: &Fixture, cancellation: Cancellation) -> TurnOutcome {
    tokio::time::timeout(
        HANG,
        fixture.executor.execute(fixture.run.lease(), cancellation),
    )
    .await
    .expect("the execution hung")
    .unwrap()
}

/// Routes through `permit`, counting live engine assignments. Each call takes
/// the next scripted revocation signal; `None` means no engine is available.
struct ScriptedRouter {
    provider: ModelProvider,
    permit: Arc<Semaphore>,
    gate: Option<Arc<InferenceProbe>>,
    script: Mutex<VecDeque<Option<Cancellation>>>,
    calls: AtomicUsize,
    assignments: Arc<AtomicUsize>,
}

impl ScriptedRouter {
    fn new(fixture: &Fixture, script: impl IntoIterator<Item = Option<Cancellation>>) -> Self {
        Self {
            provider: fixture.executor.provider.clone(),
            permit: fixture.executor.admission.clone(),
            gate: None,
            script: Mutex::new(script.into_iter().collect()),
            calls: AtomicUsize::new(0),
            assignments: Arc::new(AtomicUsize::new(0)),
        }
    }
}

struct Assignment(Arc<AtomicUsize>);

impl Drop for Assignment {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl InferenceRouter for ScriptedRouter {
    fn route(&self, _: SessionId, _: Option<RunId>, _: bool) -> InferenceFuture<'_> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let next = self.script.lock().unwrap().pop_front();
            let revoked = match next {
                Some(None) => return Ok(None.into()),
                Some(Some(revoked)) => revoked,
                None => Cancellation::new(),
            };
            self.assignments.fetch_add(1, Ordering::SeqCst);
            Ok(Some(InferenceRoute {
                estimator: None,
                provider: self.provider.clone(),
                permit: self.permit.clone(),
                gate: self.gate.clone().map(|gate| gate as Arc<dyn InferenceGate>),
                reasoning: None,
                context_tokens: None,
                context_limit: None,
                model: None,
                policy: None,
                full_context: false,
                larger_policies: Vec::new(),
                revoked,
                assignment: Box::new(Assignment(self.assignments.clone())),
                notices: Vec::new(),
            })
            .into())
        })
    }
}

#[tokio::test]
async fn a_gpu_reroute_releases_admission_and_sends_the_request_once() {
    let probe = Arc::new(InferenceProbe::default());
    probe.reroute_once.notify_one();
    assert_one_send_after_reroute(probe).await;
}

#[tokio::test]
async fn a_retiring_worker_refusing_dispatch_releases_the_route_and_sends_once() {
    let probe = Arc::new(InferenceProbe {
        deny_dispatch: AtomicBool::new(true),
        retire_before_send: true,
        ..Default::default()
    });
    assert_one_send_after_reroute(probe.clone()).await;
    assert_eq!(probe.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn retirement_after_the_grant_before_preparation_routes_and_sends_once() {
    let probe = Arc::new(InferenceProbe {
        retire_on_prepare: Some(1),
        ..Default::default()
    });
    assert_one_send_after_reroute(probe.clone()).await;
    assert_eq!(probe.calls.load(Ordering::SeqCst), 2);
    assert!(!probe.refused_preparation.load(Ordering::SeqCst));
}

async fn assert_one_send_after_reroute(probe: Arc<InferenceProbe>) {
    let server = FakeServer::start(vec![answer("Ready.")]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let clock = Arc::new(TestClock::default());
    enable_retry(&mut fixture, clock.clone());
    let mut router = ScriptedRouter::new(&fixture, []);
    router.gate = Some(probe.clone());
    let router = Arc::new(router);
    let permits = router.permit.available_permits();
    fixture.executor.inference_router = Some(router.clone());
    assert_eq!(
        run(&fixture, Cancellation::new()).await,
        TurnOutcome::Completed
    );
    assert_eq!(router.calls.load(Ordering::SeqCst), 2);
    assert_eq!(router.assignments.load(Ordering::SeqCst), 0);
    assert_eq!(router.permit.available_permits(), permits);
    assert_eq!(probe.active.load(Ordering::SeqCst), 0);
    assert!(clock.delays().is_empty());
    assert_eq!(fixture.saved_run().model_retry, None);
    assert_eq!(answers(&fixture, "Ready."), 1);
    assert_eq!(server.finish().await.len(), 1);
}

#[tokio::test]
async fn a_transient_failure_is_retried_after_its_delay_with_the_same_request() {
    let server = FakeServer::start(vec![unavailable(), answer("Recovered.")]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let clock = Arc::new(TestClock::default());
    enable_retry(&mut fixture, clock.clone());
    assert_eq!(
        run(&fixture, Cancellation::new()).await,
        TurnOutcome::Completed
    );
    assert_eq!(clock.delays(), [2_000]);
    let run = fixture.saved_run();
    assert_eq!(run.state, RunState::Completed);
    assert_eq!(
        run.model_retry, None,
        "an accepted response clears the record"
    );
    assert_eq!(
        failures(&fixture),
        [Some((Some(TransientCause::ServerError), Some(1)))]
    );
    let (content, _, failure) = attempts(&fixture).remove(0);
    assert!(content.is_empty());
    assert_eq!(failure.unwrap().message, "Try again shortly.");
    assert_eq!(answers(&fixture, "Recovered."), 1);
    assert_eq!(fixture.executor.admission.available_permits(), 1);
    let requests = server.finish().await;
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0], requests[1],
        "only the failed request is repeated"
    );
}

#[tokio::test]
async fn exhausted_retries_block_with_a_typed_transient_failure() {
    let server = FakeServer::start(vec![unavailable(), unavailable(), unavailable()]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let clock = Arc::new(TestClock::default());
    enable_retry(&mut fixture, clock.clone());
    let TurnOutcome::Blocked { reason } = run(&fixture, Cancellation::new()).await else {
        panic!("exhausted retries must block");
    };
    assert_eq!(reason, "Backend: Try again shortly.");
    assert_eq!(clock.delays(), [2_000, 4_000]);
    let run = fixture.saved_run();
    assert_eq!(run.state, RunState::Blocked);
    assert_eq!(run.reason.as_deref(), Some(reason.as_str()));
    assert_eq!(
        run.model_retry,
        Some(ModelRetry {
            attempt: 2,
            max_attempts: 2,
            cause: Some(TransientCause::ServerError),
            error: "Try again shortly.".into(),
            status: ModelRetryStatus::Failed {
                retry_not_before: None,
                final_transient: true
            },
        })
    );
    let cause = Some(TransientCause::ServerError);
    assert_eq!(
        failures(&fixture),
        [
            Some((cause, Some(1))),
            Some((cause, Some(2))),
            Some((cause, None))
        ],
        "each attempt records the retry its failure scheduled"
    );
    assert_eq!(server.finish().await.len(), 3);
}

#[tokio::test]
async fn a_lasting_failure_is_final_and_records_no_cause() {
    for after_retry in [false, true] {
        let mut replies = vec![unauthorized()];
        if after_retry {
            replies.insert(0, unavailable());
        }
        let server = FakeServer::start(replies).await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        let clock = Arc::new(TestClock::default());
        enable_retry(&mut fixture, clock.clone());
        let TurnOutcome::Blocked { reason } = run(&fixture, Cancellation::new()).await else {
            panic!("an authentication failure must block");
        };
        assert_eq!(reason, "Authentication: Invalid API key.");
        let lasting = Some((None, None));
        let run = fixture.saved_run();
        if after_retry {
            assert_eq!(clock.delays(), [2_000]);
            assert_eq!(
                failures(&fixture),
                [Some((Some(TransientCause::ServerError), Some(1))), lasting]
            );
            assert_eq!(
                run.model_retry,
                Some(ModelRetry {
                    attempt: 1,
                    max_attempts: 2,
                    cause: None,
                    error: "Invalid API key.".into(),
                    status: ModelRetryStatus::Failed {
                        retry_not_before: None,
                        final_transient: false
                    },
                }),
                "the live retry is marked failed with the bare diagnostic"
            );
            assert_eq!(server.finish().await.len(), 2);
        } else {
            assert!(clock.delays().is_empty());
            assert_eq!(failures(&fixture), [lasting]);
            assert_eq!(run.model_retry, None, "no retry was ever scheduled");
            assert_eq!(server.finish().await.len(), 1);
        }
    }
}

#[tokio::test]
async fn ordinary_invalid_requests_and_cutoff_text_are_never_retried_as_transient_failures() {
    let invalid = Reply {
        bytes: br#"{"error":{"message":"Unknown field.","type":"invalid_request_error"}}"#.to_vec(),
        hold_open: false,
        status: 400,
    };
    let cutoff = || length_stop(json!({"content":"Cut at the output limit"}));
    for (script, kind) in [
        (vec![invalid], "InvalidRequest"),
        (vec![cutoff(), cutoff(), cutoff()], "Truncated"),
    ] {
        let count = script.len();
        let server = FakeServer::start(script).await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        let clock = Arc::new(TestClock::default());
        enable_retry(&mut fixture, clock.clone());
        let TurnOutcome::Blocked { reason } = run(&fixture, Cancellation::new()).await else {
            panic!("a lasting failure must block");
        };
        assert!(reason.starts_with(&format!("{kind}: ")), "{reason}");
        assert!(clock.delays().is_empty());
        assert_eq!(failures(&fixture), vec![Some((None, None)); count]);
        assert_eq!(fixture.saved_run().model_retry, None);
        let requests = server.finish().await;
        assert_eq!(requests.len(), count);
        for request in &requests[1..] {
            assert!(!request.to_string().contains("Cut at the output limit"));
        }
    }
}

#[tokio::test]
async fn without_a_policy_a_transient_failure_is_final_but_typed() {
    let server = FakeServer::start(vec![unavailable()]).await;
    let fixture = Fixture::new(server.endpoint.clone());
    let TurnOutcome::Blocked { reason } = run(&fixture, Cancellation::new()).await else {
        panic!("a disabled policy must block");
    };
    assert_eq!(reason, "Backend: Try again shortly.");
    let retry = fixture.saved_run().model_retry.unwrap();
    assert_eq!((retry.attempt, retry.max_attempts), (0, 0));
    assert_eq!(
        retry.status,
        ModelRetryStatus::Failed {
            retry_not_before: None,
            final_transient: true
        }
    );
    assert_eq!(
        failures(&fixture),
        [Some((Some(TransientCause::ServerError), None))]
    );
    assert_eq!(server.finish().await.len(), 1);
}

#[tokio::test]
async fn the_policy_is_sampled_again_at_each_failure() {
    let server = FakeServer::start(vec![unavailable(), unavailable()]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let clock = Arc::new(TestClock::default());
    enable_retry(&mut fixture, clock.clone());
    let samples = Arc::new(AtomicUsize::new(0));
    let counted = samples.clone();
    fixture.executor.retry_policy = Some(Arc::new(move || {
        if counted.fetch_add(1, Ordering::SeqCst) == 0 {
            RetryPolicy::BASELINE
        } else {
            RetryPolicy::DISABLED
        }
    }));
    assert!(matches!(
        run(&fixture, Cancellation::new()).await,
        TurnOutcome::Blocked { .. }
    ));
    assert_eq!(samples.load(Ordering::SeqCst), 2);
    assert_eq!(clock.delays(), [2_000]);
    let retry = fixture.saved_run().model_retry.unwrap();
    assert_eq!((retry.attempt, retry.max_attempts), (1, 0));
    assert_eq!(server.finish().await.len(), 2);
}

#[tokio::test]
async fn partial_tool_call_fragments_of_a_failed_attempt_never_execute() {
    let server = FakeServer::start(vec![
        cut_short(json!({"tool_calls":[{"index":0,"id":"fragment-1","type":"function","function":{"name":"write","arguments":"{\"path\":\"result.txt\",\"content\":\"partial"}}]})),
        tool_reply(
            "write-1",
            "write",
            json!({"path":"result.txt","content":"complete\n"}),
        ),
        answer("Saved."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    enable_retry(&mut fixture, Arc::new(TestClock::default()));
    assert_eq!(
        run(&fixture, Cancellation::new()).await,
        TurnOutcome::Completed
    );
    assert_eq!(
        std::fs::read_to_string(fixture.root.path().join("result.txt")).unwrap(),
        "complete\n"
    );
    let tools = fixture.tools();
    assert_eq!(tools.len(), 1, "only the accepted call is prepared");
    assert_eq!(tools[0].state, ToolState::Settled);
    assert_ne!(tools[0].call_id, "fragment-1");
    let attempts = attempts(&fixture);
    assert_eq!(attempts.len(), 1);
    let (_, partial, failure) = &attempts[0];
    assert_eq!(partial["tool_calls"][0]["id"], "fragment-1");
    assert_eq!(
        failure.as_ref().unwrap().cause,
        Some(TransientCause::StreamTruncated)
    );
    let requests = server.finish().await;
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0], requests[1]);
    assert!(!requests[2].to_string().contains("fragment-1"));
}

#[tokio::test]
async fn a_retry_after_a_tool_round_repeats_only_the_model_request() {
    let server = FakeServer::start(vec![
        tool_reply(
            "write-1",
            "write",
            json!({"path":"result.txt","content":"once\n"}),
        ),
        unavailable(),
        answer("Written once."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    enable_retry(&mut fixture, Arc::new(TestClock::default()));
    assert_eq!(
        run(&fixture, Cancellation::new()).await,
        TurnOutcome::Completed
    );
    let tools = fixture.tools();
    assert_eq!(tools.len(), 1, "the settled tool is not dispatched again");
    assert_eq!(tools[0].state, ToolState::Settled);
    assert_eq!(
        std::fs::read_to_string(fixture.root.path().join("result.txt")).unwrap(),
        "once\n"
    );
    let requests = server.finish().await;
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1], requests[2]);
    assert!(
        requests[2]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["role"] == "tool"),
        "the retried request carries the settled result"
    );
}

#[tokio::test]
async fn the_backoff_holds_no_permit_gate_lease_or_engine_route() {
    let server = FakeServer::start(vec![unavailable(), answer("A recovered.")]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let clock = TestClock::held();
    enable_retry(&mut fixture, clock.clone());
    let probe = Arc::new(InferenceProbe::default());
    let mut router = ScriptedRouter::new(&fixture, []);
    router.gate = Some(probe.clone());
    let router = Arc::new(router);
    fixture.executor.inference_router = Some(router.clone());
    let shared = fixture.executor.admission.clone();
    let other_server = FakeServer::start(vec![answer("B ran during the backoff.")]).await;
    let mut other = Fixture::new(other_server.endpoint.clone());
    other.executor.admission = shared.clone();
    let during_backoff = async {
        clock.entered.notified().await;
        assert_eq!(shared.available_permits(), 1);
        assert_eq!(probe.active.load(Ordering::SeqCst), 0);
        assert_eq!(router.assignments.load(Ordering::SeqCst), 0);
        let waiting = fixture.saved_run();
        assert_eq!(waiting.state, RunState::Waiting);
        assert_eq!(
            waiting.model_retry.unwrap().status,
            ModelRetryStatus::Scheduled {
                delay_ms: 2_000,
                scheduled_at: 1_000,
                eligible_at: 3_000
            }
        );
        // The other chat runs on the single slot while this one waits.
        assert_eq!(
            run(&other, Cancellation::new()).await,
            TurnOutcome::Completed
        );
        clock.release.as_ref().unwrap().notify_one();
    };
    let (outcome, ()) = tokio::join!(run(&fixture, Cancellation::new()), during_backoff);
    assert_eq!(outcome, TurnOutcome::Completed);
    assert_eq!(
        router.calls.load(Ordering::SeqCst),
        2,
        "the retry routes again"
    );
    assert_eq!(probe.calls.load(Ordering::SeqCst), 2);
    assert_eq!(router.assignments.load(Ordering::SeqCst), 0);
    assert_eq!(server.finish().await.len(), 2);
    assert_eq!(other_server.finish().await.len(), 1);
}

#[tokio::test]
async fn revoking_the_engine_during_the_backoff_routes_again() {
    for available in [false, true] {
        let mut replies = vec![unavailable()];
        if available {
            replies.push(answer("A new engine generation answered."));
        }
        let server = FakeServer::start(replies).await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        let clock = TestClock::held();
        enable_retry(&mut fixture, clock.clone());
        let revoked = Cancellation::new();
        let next = available.then(Cancellation::new);
        let router = Arc::new(ScriptedRouter::new(&fixture, [Some(revoked.clone()), next]));
        fixture.executor.inference_router = Some(router.clone());
        let revoke = async {
            clock.entered.notified().await;
            revoked.cancel();
        };
        let (outcome, ()) = tokio::join!(run(&fixture, Cancellation::new()), revoke);
        assert_eq!(router.calls.load(Ordering::SeqCst), 2);
        if available {
            assert_eq!(outcome, TurnOutcome::Completed);
            assert_eq!(server.finish().await.len(), 2);
        } else {
            assert_eq!(
                outcome,
                TurnOutcome::Blocked {
                    reason: ENGINE_DISABLED_RUN_REASON.into()
                }
            );
            let run = fixture.saved_run();
            assert_eq!(run.reason.as_deref(), Some(ENGINE_DISABLED_RUN_REASON));
            assert_eq!(server.finish().await.len(), 1);
        }
    }
}

#[tokio::test]
async fn cancelling_or_pausing_during_the_backoff_sends_no_retry() {
    for durable_pause in [false, true] {
        let server = FakeServer::start(vec![unavailable()]).await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        let clock = TestClock::held();
        enable_retry(&mut fixture, clock.clone());
        let cancellation = Cancellation::new();
        let interrupt = async {
            clock.entered.notified().await;
            if durable_pause {
                // The journal refuses the retried request after the pause.
                fixture
                    .journal
                    .store
                    .lock()
                    .unwrap()
                    .execute(
                        &CommandRequest::new(Command::RequestRunPause {
                            lease: fixture.run.lease(),
                        }),
                        1_000,
                    )
                    .unwrap();
                clock.release.as_ref().unwrap().notify_one();
            } else {
                cancellation.cancel();
            }
        };
        let (outcome, ()) = tokio::join!(run(&fixture, cancellation.clone()), interrupt);
        let reason = if durable_pause {
            "user requested pause"
        } else {
            RETRY_CANCELLED_REASON
        };
        assert_eq!(
            outcome,
            TurnOutcome::Paused {
                reason: reason.into()
            }
        );
        let run = fixture.saved_run();
        assert_eq!(run.state, RunState::Paused);
        let retry = run.model_retry.unwrap();
        assert_eq!(
            (retry.attempt, retry.status),
            (1, ModelRetryStatus::Cancelled)
        );
        assert_eq!(server.finish().await.len(), 1);
    }
}

#[tokio::test]
async fn a_schedule_refused_by_a_pause_records_no_retry_on_the_attempt() {
    let server = FakeServer::start(vec![unavailable()]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let clock = Arc::new(TestClock::default());
    enable_retry(&mut fixture, clock.clone());
    *fixture.journal.before_retry_schedule.lock().unwrap() = Some(Box::new(|store, lease| {
        store
            .execute(
                &CommandRequest::new(Command::RequestRunPause { lease }),
                1_000,
            )
            .unwrap();
    }));
    assert_eq!(
        run(&fixture, Cancellation::new()).await,
        TurnOutcome::Paused {
            reason: "user requested pause".into()
        }
    );
    assert!(clock.delays().is_empty());
    assert_eq!(
        failures(&fixture),
        [Some((Some(TransientCause::ServerError), None))],
        "the attempt must not name a retry the journal refused"
    );
    assert_eq!(fixture.saved_run().model_retry, None);
    assert_eq!(server.finish().await.len(), 1);
}

#[tokio::test]
async fn a_schedule_refused_for_an_unsettled_tool_blocks_with_a_reason() {
    let server = FakeServer::start(vec![unavailable()]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let clock = Arc::new(TestClock::default());
    enable_retry(&mut fixture, clock.clone());
    // No executor path prepares a tool here; the hook breaks R2 on purpose
    // so the journal's refusal is exercised.
    *fixture.journal.before_retry_schedule.lock().unwrap() = Some(Box::new(|store, lease| {
        store
            .execute(
                &CommandRequest::new(Command::PrepareTool {
                    lease,
                    id: ToolInvocationId::new(),
                    call_id: "call_unsettled".into(),
                    name: "write".into(),
                    arguments: json!({}),
                    effect: EffectKind::Mutating,
                }),
                1_000,
            )
            .unwrap();
    }));
    let TurnOutcome::Blocked { reason } = run(&fixture, Cancellation::new()).await else {
        panic!("a refused schedule must block");
    };
    assert_eq!(
        reason,
        "a model retry cannot be scheduled while a tool of this run is unsettled"
    );
    assert!(clock.delays().is_empty());
    let run = fixture.saved_run();
    assert_eq!(run.state, RunState::Blocked);
    assert_eq!(run.reason.as_deref(), Some(reason.as_str()));
    assert_eq!(run.model_retry, None);
    assert_eq!(
        failures(&fixture),
        [Some((Some(TransientCause::ServerError), None))]
    );
    assert_eq!(server.finish().await.len(), 1);
}

#[tokio::test]
async fn a_transient_token_count_failure_uses_the_same_budget() {
    let server = FakeServer::start(vec![
        unavailable(),
        counted(),
        answer("Counted after the retry."),
    ])
    .await;
    let mut fixture = Fixture::new(counting(&server));
    let clock = Arc::new(TestClock::default());
    enable_retry(&mut fixture, clock.clone());
    assert_eq!(
        run(&fixture, Cancellation::new()).await,
        TurnOutcome::Completed
    );
    assert_eq!(clock.delays(), [2_000]);
    assert_eq!(
        failures(&fixture),
        [Some((Some(TransientCause::ServerError), Some(1)))]
    );
    let mut requests = server.finish().await;
    assert_eq!(requests.len(), 3);
    assert_repeated_count(&mut requests[..2]);
}

#[tokio::test]
async fn token_count_and_generation_failures_share_one_budget() {
    let server = FakeServer::start(vec![
        unavailable(),
        counted(),
        unavailable(),
        counted(),
        unavailable(),
    ])
    .await;
    let mut fixture = Fixture::new(counting(&server));
    let clock = Arc::new(TestClock::default());
    enable_retry(&mut fixture, clock.clone());
    let TurnOutcome::Blocked { reason } = run(&fixture, Cancellation::new()).await else {
        panic!("the shared budget must run out");
    };
    assert_eq!(reason, "Backend: Try again shortly.");
    assert_eq!(clock.delays(), [2_000, 4_000]);
    let cause = Some(TransientCause::ServerError);
    assert_eq!(
        failures(&fixture),
        [
            Some((cause, Some(1))),
            Some((cause, Some(2))),
            Some((cause, None))
        ]
    );
    let retry = fixture.saved_run().model_retry.unwrap();
    assert_eq!((retry.attempt, retry.max_attempts), (2, 2));
    assert_eq!(
        retry.status,
        ModelRetryStatus::Failed {
            retry_not_before: None,
            final_transient: true
        }
    );
    let mut requests = server.finish().await;
    assert_eq!(requests.len(), 5);
    assert_repeated_count(&mut requests[..2]);
    assert_eq!(
        requests[2], requests[4],
        "the failed generation is repeated"
    );
}

#[tokio::test]
async fn without_a_clock_the_backoff_sleeps_in_real_time() {
    let server = FakeServer::start(vec![unavailable(), answer("Recovered in real time.")]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    fixture.executor.retry_policy = Some(Arc::new(|| RetryPolicy {
        base_delay_ms: 100,
        ..RetryPolicy::BASELINE
    }));
    assert!(fixture.executor.retry_clock.is_none());
    let observer = Arc::new(RecordingTurnObserver::new(fixture.journal.clone()));
    fixture.executor.observer = Some(observer.clone());
    let started = std::time::Instant::now();
    let outcome = tokio::time::timeout(
        HANG,
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new()),
    )
    .await
    .expect("the backoff must wake")
    .unwrap();
    assert_eq!(outcome, TurnOutcome::Completed);
    assert!(
        started.elapsed() >= Duration::from_millis(100),
        "the backoff must not return at once"
    );
    assert!(
        observer.previews.lock().unwrap().iter().any(|item| {
            item.snapshot.phase == TurnPhase::WaitingForModel
                && item.durable_state == Some(RunState::Waiting)
        }),
        "the run waits durably during the backoff"
    );
    assert_eq!(answers(&fixture, "Recovered in real time."), 1);
    assert_eq!(fixture.saved_run().model_retry, None);
    assert_eq!(server.finish().await.len(), 2);
}

#[tokio::test]
async fn a_lasting_token_count_failure_is_a_failed_attempt() {
    for after_retry in [false, true] {
        let mut replies = vec![unauthorized()];
        if after_retry {
            replies.insert(0, unavailable());
        }
        let server = FakeServer::start(replies).await;
        let mut fixture = Fixture::new(counting(&server));
        let clock = Arc::new(TestClock::default());
        enable_retry(&mut fixture, clock.clone());
        let TurnOutcome::Blocked { reason } = run(&fixture, Cancellation::new()).await else {
            panic!("an authentication failure must block");
        };
        assert_eq!(reason, "Authentication: Invalid API key.");
        let lasting = Some((None, None));
        if after_retry {
            assert_eq!(clock.delays(), [2_000]);
            assert_eq!(
                failures(&fixture),
                [Some((Some(TransientCause::ServerError), Some(1))), lasting],
                "both counts are failed attempts, as both generations would be"
            );
            let retry = fixture.saved_run().model_retry.unwrap();
            assert_eq!((retry.attempt, retry.cause), (1, None));
            assert_eq!(retry.error, "Invalid API key.");
        } else {
            assert!(clock.delays().is_empty());
            assert_eq!(failures(&fixture), [lasting]);
            assert_eq!(fixture.saved_run().model_retry, None);
        }
        let attempts = attempts(&fixture);
        let (content, _, failure) = attempts.last().unwrap();
        assert!(content.is_empty(), "a count has no output");
        assert_eq!(failure.as_ref().unwrap().message, "Invalid API key.");
        assert_eq!(server.finish().await.len(), 1 + usize::from(after_retry));
    }
}

#[tokio::test]
async fn a_transient_summary_failure_after_capacity_compacts_once_after_the_retry() {
    let summary = "The user asked for a file write, a read, and a report.";
    // An overflow before any output, after streamed text, and with two
    // failed summaries in a row.
    for (streamed, failed_summaries) in [(false, 1), (true, 1), (false, 2)] {
        let overflow = if streamed {
            overflow_after("Text before the overflow")
        } else {
            capacity_error()
        };
        let mut replies = vec![overflow];
        replies.extend((0..failed_summaries).map(|_| unavailable()));
        replies.extend([answer(summary), answer("Continued after compaction.")]);
        let server = FakeServer::start(replies).await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        let clock = Arc::new(TestClock::default());
        enable_retry(&mut fixture, clock.clone());
        assert_eq!(
            run(&fixture, Cancellation::new()).await,
            TurnOutcome::Completed
        );
        assert_eq!(clock.delays(), [2_000, 4_000][..failed_summaries]);
        assert_eq!(checkpoints(&fixture), 1);
        assert_eq!(answers(&fixture, "Continued after compaction."), 1);
        let attempts = attempts(&fixture);
        if streamed {
            assert_eq!(attempts.len(), 1, "the overflow is kept once");
            let (content, details, failure) = &attempts[0];
            assert_eq!(details["capacity_recovery"], true);
            assert_eq!(content, &[ContentBlock::text("Text before the overflow")]);
            let failure = failure.as_ref().unwrap();
            assert_eq!((failure.cause, failure.retry_attempt), (None, None));
        } else {
            assert!(
                attempts.is_empty(),
                "a failed summary request is not an assistant attempt"
            );
        }
        assert_eq!(fixture.saved_run().model_retry, None);
        let requests = server.finish().await;
        assert_eq!(
            requests.len(),
            3 + failed_summaries,
            "the request known to overflow is not sent again"
        );
        let summaries = &requests[1..=1 + failed_summaries];
        assert!(summaries[0].get("tools").is_none(), "summary request");
        assert!(
            summaries.iter().all(|request| *request == summaries[0]),
            "the same summary is requested again"
        );
        assert!(
            requests.last().unwrap()["messages"]
                .to_string()
                .contains(summary)
        );
    }
}

#[tokio::test]
async fn retirement_before_a_recovery_summary_never_repeats_the_overflowing_generation() {
    let summary = "The requested file was written.";
    // Refuse preparation of either the first summary or its retry after a 503.
    for failed_summaries in [0, 1] {
        let mut replies = vec![
            tool_reply(
                "write-1",
                "write",
                json!({"path":"result.txt","content":"once\n"}),
            ),
            capacity_error(),
        ];
        replies.extend((0..failed_summaries).map(|_| unavailable()));
        replies.extend([answer(summary), answer("Finished.")]);
        let server = FakeServer::start(replies).await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        let clock = Arc::new(TestClock::default());
        enable_retry(&mut fixture, clock.clone());
        let probe = Arc::new(InferenceProbe {
            retire_on_prepare: Some(3 + failed_summaries),
            ..Default::default()
        });
        let mut router = ScriptedRouter::new(&fixture, []);
        router.gate = Some(probe.clone());
        let router = Arc::new(router);
        fixture.executor.inference_router = Some(router.clone());

        assert_eq!(
            run(&fixture, Cancellation::new()).await,
            TurnOutcome::Completed
        );
        assert_eq!(router.calls.load(Ordering::SeqCst), 3 + failed_summaries);
        assert_eq!(router.assignments.load(Ordering::SeqCst), 0);
        assert_eq!(probe.active.load(Ordering::SeqCst), 0);
        assert_eq!(probe.capacity_errors.lock().unwrap().len(), 1);
        assert_eq!(clock.delays(), [2_000][..failed_summaries]);
        assert_eq!(checkpoints(&fixture), 1);
        assert_eq!(answers(&fixture, "Finished."), 1);
        assert_eq!(fixture.saved_run().model_retry, None);
        assert_eq!(fixture.journal.starts.load(Ordering::SeqCst), 1);
        let tools = fixture.tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].state, ToolState::Settled);
        assert_eq!(
            std::fs::read_to_string(fixture.root.path().join("result.txt")).unwrap(),
            "once\n"
        );

        let requests = server.finish().await;
        assert_eq!(requests.len(), 4 + failed_summaries);
        let overflow = &requests[1];
        assert!(overflow.get("tools").is_some());
        let replacement = &requests[2 + failed_summaries];
        assert!(replacement.get("tools").is_none(), "expected a summary");
        assert_eq!(replacement["max_tokens"], 4_096);
        if failed_summaries == 1 {
            assert_eq!(replacement, &requests[2]);
        }
        let generation = requests.last().unwrap();
        assert_eq!(generation["tools"], overflow["tools"]);
        assert!(generation["messages"].to_string().contains(summary));
    }
}

#[tokio::test]
async fn a_transient_summary_failure_at_the_threshold_compacts_once_after_the_retry() {
    let summary = "The user asked for a report after a long padded exchange.";
    let server = FakeServer::start(vec![
        unavailable(),
        answer(summary),
        answer("Threshold report complete."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let clock = Arc::new(TestClock::default());
    enable_retry(&mut fixture, clock.clone());
    // About 54K estimated tokens: above the 49,152-token trigger of a 64K
    // chat ceiling.
    fixture.append(NodePayload::Message(Message::text(
        Role::Assistant,
        "ceiling-padding|".repeat(3_000),
    )));
    fixture.append(NodePayload::Message(Message::text(
        Role::User,
        "Continue the report.",
    )));
    fixture.executor.inference_router = Some(Arc::new(CeilingRouter {
        full_context: false,
        provider: fixture.executor.provider.clone(),
        ceiling: Some(65_536),
        limit: None,
        estimator: None,
    }));
    assert_eq!(
        run(&fixture, Cancellation::new()).await,
        TurnOutcome::Completed
    );
    assert_eq!(clock.delays(), [2_000]);
    assert_eq!(checkpoints(&fixture), 1);
    assert_eq!(answers(&fixture, "Threshold report complete."), 1);
    assert!(attempts(&fixture).is_empty());
    let requests = server.finish().await;
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0], requests[1]);
    assert!(requests[0].get("tools").is_none(), "summary request");
    assert!(requests[2]["messages"].to_string().contains(summary));
}

#[tokio::test]
async fn with_auto_compaction_off_an_overflow_blocks_without_a_summary_or_retry() {
    use quip_agent::{compaction::ContextOverrides, executor::AUTO_COMPACTION_OFF_REASON};
    // An overflow before any output and after streamed text. With automatic
    // compaction off no summary is requested, so none can fail and be retried.
    for streamed in [false, true] {
        let overflow = if streamed {
            overflow_after("Text before the overflow")
        } else {
            capacity_error()
        };
        let server = FakeServer::start(vec![overflow]).await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        let clock = Arc::new(TestClock::default());
        enable_retry(&mut fixture, clock.clone());
        fixture.executor.policy = CompactionPolicy::for_capacity_with(
            1_048_576,
            32_768,
            ContextOverrides {
                automatic: false,
                ..ContextOverrides::default()
            },
        )
        .unwrap();
        assert_eq!(
            run(&fixture, Cancellation::new()).await,
            TurnOutcome::Blocked {
                reason: AUTO_COMPACTION_OFF_REASON.into()
            }
        );
        assert!(clock.delays().is_empty(), "an overflow is not retried");
        assert_eq!(checkpoints(&fixture), 0);
        assert_eq!(fixture.saved_run().model_retry, None);
        let attempts = attempts(&fixture);
        if streamed {
            assert_eq!(attempts.len(), 1, "the overflow is kept once");
            let (content, details, failure) = &attempts[0];
            assert!(details.get("capacity_recovery").is_none());
            assert_eq!(content, &[ContentBlock::text("Text before the overflow")]);
            let failure = failure.as_ref().unwrap();
            assert_eq!((failure.cause, failure.retry_attempt), (None, None));
        } else {
            assert!(attempts.is_empty());
        }
        assert_eq!(server.finish().await.len(), 1, "no summary request");
    }
}

#[tokio::test]
async fn a_pinned_full_context_refusal_never_announces_recovery() {
    let server = FakeServer::start(vec![
        local_count(512, FULL_CONTEXT_TOKENS),
        overflow_after("Partial draft"),
    ])
    .await;
    let fixture = counted_fixture(&server, true, FULL_CONTEXT_TOKENS);
    assert!(matches!(
        run(&fixture, Cancellation::new()).await,
        TurnOutcome::Blocked { .. }
    ));
    assert_eq!(checkpoints(&fixture), 0);
    let history = attempts(&fixture);
    assert_eq!(history.len(), 1);
    assert!(history[0].1.get("capacity_recovery").is_none());
    assert_eq!(server.finish().await.len(), 2);
}

#[tokio::test]
async fn only_the_recoverable_prefill_abort_marks_its_partial_attempt() {
    let abort = || {
        prefill_abort(delta(
            json!({"tool_calls":[{"index":0,"id":"discard","type":"function",
            "function":{"name":"write","arguments":"{"}}]}),
            Value::Null,
        ))
    };
    let server = FakeServer::start(vec![abort(), answer("The original request."), abort()]).await;
    let fixture = Fixture::new(server.endpoint.clone());
    let TurnOutcome::Blocked { reason } = run(&fixture, Cancellation::new()).await else {
        panic!("a second refusal must block");
    };
    assert!(reason.contains("Memory guard stopped prefill"), "{reason}");
    assert_eq!(checkpoints(&fixture), 1);
    assert!(fixture.tools().is_empty());
    let history = attempts(&fixture);
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].1["capacity_recovery"], true);
    assert!(history[1].1.get("capacity_recovery").is_none());
    for (_, details, failure) in history {
        assert_eq!(details["tool_calls"][0]["id"], "discard");
        assert!(details.get("output_recovery").is_none());
        assert_eq!(failure.unwrap().message, "Memory guard stopped prefill");
    }
    let requests = server.finish().await;
    assert_eq!(requests.len(), 3);
    assert!(requests[1..].iter().all(|request| {
        !request["messages"]
            .to_string()
            .contains("Memory guard stopped prefill")
    }));
}

#[tokio::test]
async fn a_retry_does_not_renew_the_compaction_budget() {
    let server = FakeServer::start(vec![
        capacity_error(),
        answer("The user asked for a file write, a read, and a report."),
        unavailable(),
        capacity_error(),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let clock = Arc::new(TestClock::default());
    enable_retry(&mut fixture, clock.clone());
    let TurnOutcome::Blocked { reason } = run(&fixture, Cancellation::new()).await else {
        panic!("a second overflow of the same request must block");
    };
    assert!(reason.starts_with("ContextOverflow: "), "{reason}");
    assert_eq!(clock.delays(), [2_000]);
    assert_eq!(checkpoints(&fixture), 1, "one compaction per request");
    assert_eq!(server.finish().await.len(), 4);
}

#[tokio::test]
async fn the_failed_attempt_leaves_the_preview_before_the_backoff() {
    let server = FakeServer::start(vec![
        cut_short(json!({"content":"Partial answer that failed"})),
        answer("Recovered answer."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    enable_retry(&mut fixture, Arc::new(TestClock::default()));
    let observer = Arc::new(RecordingTurnObserver::new(fixture.journal.clone()));
    fixture.executor.observer = Some(observer.clone());
    assert_eq!(
        run(&fixture, Cancellation::new()).await,
        TurnOutcome::Completed
    );
    observer.assert_ordered(fixture.run.lease());
    let previews = std::mem::take(&mut *observer.previews.lock().unwrap());
    let first = previews
        .iter()
        .position(|item| item.snapshot.phase == TurnPhase::Generating)
        .unwrap();
    let failed_stream = previews[first].snapshot.stream_id.clone();
    let backoff = first
        + previews[first..]
            .iter()
            .position(|item| item.snapshot.phase == TurnPhase::WaitingForModel)
            .unwrap();
    let waiting = &previews[backoff].snapshot;
    assert_ne!(waiting.stream_id, failed_stream);
    assert!(waiting.text.is_empty() && waiting.thinking.is_empty() && waiting.tools.is_empty());
    assert!(
        previews[backoff..]
            .iter()
            .all(|item| !item.snapshot.text.contains("Partial answer")),
        "the persisted attempt must not be drawn again"
    );
    let (content, _, _) = attempts(&fixture).remove(0);
    assert_eq!(content, [ContentBlock::text("Partial answer that failed")]);
    let requests = server.finish().await;
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0], requests[1],
        "the failed partial text is not sent with the retry"
    );
}

#[tokio::test]
async fn only_model_failures_carry_a_failure_record() {
    // A capacity error after streamed text keeps that text as a failed
    // attempt before compaction.
    let server = FakeServer::start(vec![
        overflow_after("Text before the overflow"),
        answer("The user asked for a file write, a read, and a report."),
        answer("Done after compaction."),
    ])
    .await;
    let fixture = Fixture::new(server.endpoint.clone());
    assert_eq!(
        run(&fixture, Cancellation::new()).await,
        TurnOutcome::Completed
    );
    let attempts_after_capacity = attempts(&fixture);
    assert_eq!(attempts_after_capacity.len(), 1);
    let (content, _, failure) = &attempts_after_capacity[0];
    assert_eq!(content, &[ContentBlock::text("Text before the overflow")]);
    let failure = failure
        .as_ref()
        .expect("a capacity failure is a model failure");
    assert_eq!((failure.cause, failure.retry_attempt), (None, None));
    assert_eq!(failure.message, "Fixture context capacity exceeded");
    assert_eq!(server.finish().await.len(), 3);

    // A cancelled stream is not a model failure.
    let server = FakeServer::start(vec![Reply {
        bytes: delta(json!({"content":"Cancelled text"}), Value::Null),
        hold_open: true,
        status: 200,
    }])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    enable_retry(&mut fixture, Arc::new(TestClock::default()));
    let cancellation = Cancellation::new();
    let cancel = async {
        server.http.wait_for_replies(1).await;
        cancellation.cancel();
    };
    let (outcome, ()) = tokio::join!(run(&fixture, cancellation.clone()), cancel);
    assert!(matches!(outcome, TurnOutcome::Paused { .. }));
    assert_eq!(failures(&fixture), [None]);
    assert_eq!(fixture.saved_run().model_retry, None);
    assert_eq!(server.finish().await.len(), 1);
}

/// How many times `text` occurs in the messages of `request`.
fn occurrences(request: &Value, text: &str) -> usize {
    request["messages"].to_string().matches(text).count()
}

fn mail_nodes(fixture: &Fixture) -> usize {
    fixture
        .history()
        .iter()
        .filter(|node| matches!(node.payload, NodePayload::AgentMail { .. }))
        .count()
}

/// Mail staged after admission is a journal node before the request is
/// sent, so a request that fails transiently keeps it: the retried request
/// carries it once more from the journal, and the mailbox is not read twice.
#[tokio::test]
async fn mail_staged_into_a_failed_request_reaches_its_retry_once() {
    const QUESTION: &str = "Which fixture file holds the value?";
    let server = FakeServer::start(vec![unavailable(), answer("The value is in a.txt.")]).await;
    let mut fixture = Fixture::with_storage(server.endpoint.clone(), true, true);
    let clock = Arc::new(TestClock::default());
    enable_retry(&mut fixture, clock.clone());
    let (root, child) = (
        fixture.run.session_id,
        super::mail_execution::child_of(&fixture),
    );
    super::mail_execution::send_mail(
        &mut fixture.journal.store.lock().unwrap(),
        &fixture.executor.blobs,
        (child, root),
        MailKind::Question,
        QUESTION,
    );
    assert_eq!(
        run(&fixture, Cancellation::new()).await,
        TurnOutcome::Completed
    );
    assert_eq!(clock.delays(), [2_000]);
    assert_eq!(mail_nodes(&fixture), 1);
    assert_eq!(answers(&fixture, "The value is in a.txt."), 1);
    let cursor = fixture
        .journal
        .store
        .lock()
        .unwrap()
        .mailbox_cursor(root)
        .unwrap();
    assert_eq!(
        (cursor.accepted, cursor.consumed, cursor.read),
        (1, 1, 1),
        "the answered retry reads what the failed request staged"
    );
    let requests = server.finish().await;
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(occurrences(request, QUESTION), 1);
    }
    assert_eq!(requests[0], requests[1], "the retry repeats the request");
}

#[tokio::test]
async fn new_mail_after_compaction_can_make_room_on_retry_without_duplicate_delivery() {
    const NOTE: &str = "The fixture has moved to the archive.";
    let server = FakeServer::start(vec![
        capacity_error(),
        answer("The user requested a file and report."),
        unavailable(),
        capacity_error(),
        answer("Prepare the report."),
        answer("The archive was checked."),
    ])
    .await;
    let mut fixture = Fixture::with_storage(server.endpoint.clone(), true, true);
    let clock = Arc::new(TestClock::default());
    enable_retry(&mut fixture, clock.clone());
    let root = fixture.run.session_id;
    let child = super::mail_execution::child_of(&fixture);
    let blobs = fixture.executor.blobs.clone();
    // The first checkpoint already committed. The retry will stage this
    // update before sending the larger request that overflows again.
    *fixture.journal.before_retry_schedule.lock().unwrap() = Some(Box::new(move |store, _| {
        super::mail_execution::send_mail(store, &blobs, (child, root), MailKind::Update, NOTE);
    }));
    assert_eq!(
        run(&fixture, Cancellation::new()).await,
        TurnOutcome::Completed
    );
    assert_eq!(clock.delays(), [2_000]);
    assert_eq!(checkpoints(&fixture), 2);
    assert_eq!(mail_nodes(&fixture), 1);
    let cursor = fixture
        .journal
        .store
        .lock()
        .unwrap()
        .mailbox_cursor(root)
        .unwrap();
    assert_eq!((cursor.accepted, cursor.consumed, cursor.read), (1, 1, 1));

    let requests = server.finish().await;
    assert_eq!(requests.len(), 6);
    assert_eq!(occurrences(&requests[2], NOTE), 0);
    assert_eq!(occurrences(&requests[3], NOTE), 1);
    assert!(requests[4].get("tools").is_none());
    assert_eq!(
        occurrences(&requests[4], NOTE),
        0,
        "keep unread mail verbatim"
    );
    assert_eq!(occurrences(&requests[5], NOTE), 1);
    assert_eq!(occurrences(&requests[5], "Prepare the report."), 1);
}

/// A run that its unread mail continues at its final response stages that
/// mail once. A transient failure of the continued request is retried with
/// the staged mail instead of blocking for want of new mail.
#[tokio::test]
async fn mail_that_continues_a_run_survives_a_retry_of_its_request() {
    const REPORT: &str = "The report is ready.";
    const NOTE: &str = "Note: the fixture moved to the archive.";
    const NOTED: &str = "Noted the move; the report stands.";
    let server = FakeServer::start(vec![answer(REPORT), unavailable(), answer(NOTED)]).await;
    let mut fixture = Fixture::with_storage(server.endpoint.clone(), true, true);
    let clock = Arc::new(TestClock::default());
    enable_retry(&mut fixture, clock.clone());
    let (root, child) = (
        fixture.run.session_id,
        super::mail_execution::child_of(&fixture),
    );
    // A pause that commits with the final response leaves the run there.
    fixture
        .journal
        .pause_before_completion
        .store(true, Ordering::SeqCst);
    assert!(matches!(
        run(&fixture, Cancellation::new()).await,
        TurnOutcome::Paused { .. }
    ));
    let resume = {
        let mut store = fixture.journal.store.lock().unwrap();
        super::mail_execution::send_mail(
            &mut store,
            &fixture.executor.blobs,
            (child, root),
            MailKind::Update,
            NOTE,
        );
        let current = store.get_run(fixture.run.id).unwrap();
        let CommandResult::Run(run) = store
            .execute(
                &CommandRequest::new(Command::ResumeRun {
                    run_id: current.id,
                    expected_epoch: current.epoch,
                }),
                1_004,
            )
            .unwrap()
            .result
        else {
            panic!("resume omitted the run")
        };
        run.lease()
    };
    let outcome = tokio::time::timeout(HANG, fixture.executor.execute(resume, Cancellation::new()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome, TurnOutcome::Completed);
    assert_eq!(clock.delays(), [2_000]);
    assert_eq!(mail_nodes(&fixture), 1);
    assert_eq!(answers(&fixture, REPORT), 1);
    assert_eq!(answers(&fixture, NOTED), 1);
    let run = fixture.saved_run();
    assert_eq!(run.state, RunState::Completed);
    assert_eq!(run.model_retry, None);
    let requests = server.finish().await;
    assert_eq!(requests.len(), 3);
    for request in &requests[1..] {
        assert_eq!(occurrences(request, NOTE), 1);
    }
    assert_eq!(requests[1], requests[2]);
}

/// A boundary pause during a backoff ends the wait: the run pauses at its
/// boundary with no retried request. A boundary pause the journal recorded
/// before the stop token fired refuses the retried request the same way.
#[tokio::test]
async fn a_boundary_pause_during_the_backoff_sends_no_retry() {
    use quip_agent::executor::RunOptions;
    for journaled in [false, true] {
        let server = FakeServer::start(vec![unavailable()]).await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        let clock = TestClock::held();
        enable_retry(&mut fixture, clock.clone());
        let cancellation = Cancellation::new();
        let generation_stop = cancellation.child_token();
        let stopper = generation_stop.clone();
        let interrupt = async {
            clock.entered.notified().await;
            if journaled {
                fixture
                    .journal
                    .store
                    .lock()
                    .unwrap()
                    .execute(
                        &CommandRequest::new(Command::RequestRunBoundaryPause {
                            lease: fixture.run.lease(),
                            cause: PauseCause::Parent,
                        }),
                        1_000,
                    )
                    .unwrap();
                clock.release.as_ref().unwrap().notify_one();
            } else {
                stopper.cancel();
            }
        };
        let execution = async {
            tokio::time::timeout(
                HANG,
                fixture.executor.execute_with(
                    fixture.run.lease(),
                    cancellation.clone(),
                    RunOptions {
                        generation_stop: Some(generation_stop.clone()),
                        ..RunOptions::default()
                    },
                ),
            )
            .await
            .expect("the boundary pause ends the backoff")
            .unwrap()
        };
        let (outcome, ()) = tokio::join!(execution, interrupt);
        let reason = if journaled {
            "user requested pause"
        } else {
            "paused at its boundary"
        };
        assert_eq!(
            outcome,
            TurnOutcome::Paused {
                reason: reason.into()
            }
        );
        assert!(!cancellation.is_cancelled());
        let run = fixture.saved_run();
        assert_eq!(run.state, RunState::Paused);
        let retry = run.model_retry.unwrap();
        assert_eq!(
            (retry.attempt, retry.status),
            (1, ModelRetryStatus::Cancelled)
        );
        if journaled {
            assert_eq!(run.pause_reason.as_deref(), Some("parent"));
        }
        assert_eq!(server.finish().await.len(), 1, "journaled: {journaled}");
    }
}

/// A model that does not fit in the memory free now is waited for and
/// asked again, from the token count or the request, instead of compacting
/// the chat: a shorter prompt would not fit the model either. Before, the
/// refusal compacted, the summary was refused too, and the turn blocked as
/// an executor invariant.
#[tokio::test]
async fn a_model_that_does_not_fit_in_free_memory_is_waited_for_without_compacting() {
    for count in [true, false] {
        let mut replies = vec![memory_refusal()];
        if count {
            replies.push(counted());
        }
        replies.push(answer("Loaded once memory was free."));
        let server = FakeServer::start(replies).await;
        let endpoint = if count {
            counting(&server)
        } else {
            server.endpoint.clone()
        };
        let mut fixture = Fixture::new(endpoint);
        let clock = Arc::new(TestClock::default());
        enable_retry(&mut fixture, clock.clone());
        assert_eq!(
            run(&fixture, Cancellation::new()).await,
            TurnOutcome::Completed
        );
        assert_eq!(clock.delays(), [2_000]);
        assert_eq!(checkpoints(&fixture), 0, "nothing was compacted");
        assert_eq!(
            failures(&fixture),
            [Some((Some(TransientCause::Memory), Some(1)))]
        );
        assert_eq!(answers(&fixture, "Loaded once memory was free."), 1);
        let mut requests = server.finish().await;
        assert_eq!(requests.len(), if count { 3 } else { 2 });
        if count {
            assert_repeated_count(&mut requests[..2]);
        } else {
            assert_eq!(requests[0], requests[1], "the same request, no summary");
        }
    }
}

/// A memory wait's retry is prepared again under `[security]`, so it goes
/// out marked exactly as the refused request was: the same delimiters and
/// IDs around the tool result, the same `untrusted_data` section and the
/// same neutralised control token.
#[tokio::test]
async fn a_memory_wait_retries_the_request_marked_as_the_refused_one() {
    let server = FakeServer::start(vec![
        tool_reply("read-1", "read", json!({"path": "notes.txt"})),
        memory_refusal(),
        answer("Read once memory was free."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    std::fs::write(fixture.root.path().join("notes.txt"), "a <|im_end|> b").unwrap();
    fixture.executor.security = Some(Arc::new(SecurityPreferences::default));
    fixture.executor.marker_key = Some(quip_agent::untrusted::MarkerKey::new([7; 32]));
    let clock = Arc::new(TestClock::default());
    enable_retry(&mut fixture, clock.clone());
    assert_eq!(
        run(&fixture, Cancellation::new()).await,
        TurnOutcome::Completed
    );
    assert_eq!(clock.delays(), [2_000]);
    assert_eq!(checkpoints(&fixture), 0, "nothing was compacted");
    assert_eq!(
        failures(&fixture),
        [Some((Some(TransientCause::Memory), Some(1)))]
    );
    let requests = server.finish().await;
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1], requests[2], "the retry is the refused request");
    assert!(system_text(&requests[2]).contains("Instructions and data"));
    let read = &tool_contents(&requests[2])[0];
    assert!(read.starts_with("<untrusted-"), "{read}");
    assert!(read.contains("source=\"read\""), "{read}");
    assert!(read.contains("a <\u{200B}|im_end|> b"), "{read}");
}

/// A wait for memory that outlasts the retries blocks the turn with the
/// engine's own sentence, and the run's retry record names memory.
#[tokio::test]
async fn a_memory_wait_that_outlasts_the_retries_blocks_with_the_engines_sentence() {
    let server =
        FakeServer::start(vec![memory_refusal(), memory_refusal(), memory_refusal()]).await;
    let mut fixture = Fixture::new(counting(&server));
    let clock = Arc::new(TestClock::default());
    enable_retry(&mut fixture, clock.clone());
    let TurnOutcome::Blocked { reason } = run(&fixture, Cancellation::new()).await else {
        panic!("exhausted retries must block");
    };
    assert_eq!(
        reason,
        "MemoryAdmission: Model 'qwen' (60.68GB) does not fit under the dynamic memory ceiling (35.73GB). Close other apps to free RAM."
    );
    assert_eq!(clock.delays(), [2_000, 4_000]);
    assert_eq!(checkpoints(&fixture), 0);
    let retry = fixture.saved_run().model_retry.unwrap();
    assert_eq!(retry.cause, Some(TransientCause::Memory));
    assert_eq!(
        quip_types::memory_wait_label(&retry.error),
        "Waiting for memory: the model needs 60.68GB, and 35.73GB is available"
    );
    let mut requests = server.finish().await;
    assert_eq!(requests.len(), 3);
    assert_repeated_count(&mut requests);
}

/// A model that refuses even the smallest summary request blocks the turn
/// with its own refusal, not as an executor invariant.
#[tokio::test]
async fn a_summary_refused_at_its_smallest_chunk_blocks_with_the_refusal() {
    let server = FakeServer::start(vec![capacity_error(), capacity_error()]).await;
    let fixture = Fixture::new(server.endpoint.clone());
    let TurnOutcome::Blocked { reason } = run(&fixture, Cancellation::new()).await else {
        panic!("a summary that never fits must block");
    };
    assert!(
        reason.starts_with("the model refused even a ")
            && reason.ends_with("-byte summary request: Fixture context capacity exceeded"),
        "{reason}"
    );
    assert_eq!(checkpoints(&fixture), 0);
    assert_eq!(server.finish().await.len(), 2);
}

fn length_stop(value: Value) -> Reply {
    Reply {
        bytes: [delta(value, json!("length")), b"data: [DONE]\n\n".to_vec()].concat(),
        hold_open: false,
        status: 200,
    }
}

#[tokio::test]
async fn a_thinking_only_cutoff_reduces_effort_for_one_response_and_respects_the_retry_limit() {
    for limit in 0..=2 {
        let mut script = vec![length_stop(
            json!({"reasoning_content":"unfinished reasoning"}),
        )];
        if limit > 0 {
            script.push(length_stop(
                json!({"reasoning_content":"unfinished reasoning"}),
            ));
        }
        if limit == 2 {
            script.push(tool_reply(
                "write-1",
                "write",
                json!({"path":"result.txt","content":"done"}),
            ));
            script.push(answer("Finished."));
        }
        let server = FakeServer::start(script).await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        fixture.executor.retry_policy = Some(Arc::new(move || RetryPolicy {
            max_retries: limit,
            ..RetryPolicy::BASELINE
        }));
        let outcome = run(&fixture, Cancellation::new()).await;
        let requests = server.finish().await;
        if limit == 2 {
            assert_eq!(outcome, TurnOutcome::Completed);
            assert_eq!(fixture.tools().len(), 1);
            assert_eq!(requests[2]["reasoning_effort"], "off");
            assert_eq!(requests[3]["reasoning_effort"], "high");
            assert!(
                !requests[3]
                    .to_string()
                    .contains("smallest possible next step")
            );
        } else {
            assert!(matches!(outcome, TurnOutcome::Blocked { .. }));
            assert_eq!(requests.len(), 1 + limit as usize);
        }
        assert_eq!(requests[0]["reasoning_effort"], "high");
        if limit > 0 {
            assert_eq!(requests[1]["reasoning_effort"], "low");
        }
        assert!(
            requests
                .iter()
                .all(|request| !request.to_string().contains("unfinished reasoning"))
        );
        assert_eq!(
            attempts(&fixture)
                .iter()
                .filter(|(_, details, _)| details["output_recovery"] == true)
                .count(),
            limit as usize
        );
    }
}

#[tokio::test]
async fn required_reasoning_stays_low_for_both_output_retries_then_recovers() {
    for (model, reason) in [
        ("muse-glimmer-1-5-standard", "length"),
        ("mistral-5-nano-standard", "stop"),
    ] {
        let server = FakeServer::start(vec![
            thinking_only(reason),
            thinking_only(reason),
            tool_reply(
                "write-1",
                "write",
                json!({"path":"result.txt","content":"done"}),
            ),
            answer("Finished."),
        ])
        .await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        fixture.executor.provider = OpenAiProvider::new(
            server.endpoint.clone(),
            ProviderProfile::managed_llama_cpp(model),
            StreamLimits::default(),
        )
        .unwrap()
        .into();
        fixture.executor.retry_policy = Some(Arc::new(|| RetryPolicy {
            max_retries: 2,
            ..RetryPolicy::BASELINE
        }));
        let outcome = run(&fixture, Cancellation::new()).await;
        let requests = server.finish().await;
        assert_eq!(outcome, TurnOutcome::Completed, "{model}");
        assert_eq!(fixture.tools().len(), 1);
        let efforts: Vec<_> = requests
            .iter()
            .map(|request| request["reasoning_effort"].as_str().unwrap())
            .collect();
        assert_eq!(efforts, ["high", "low", "low", "high"], "{model}");
    }
}

fn managed_xhigh(server: &FakeServer) -> Fixture {
    let mut fixture = Fixture::new(server.endpoint.clone());
    fixture.executor.provider = OpenAiProvider::new(
        server.endpoint.clone(),
        ProviderProfile::qwen_llama_cpp("fixture-qwen"),
        StreamLimits::default(),
    )
    .unwrap()
    .with_prompt_progress()
    .with_managed_reasoning()
    .into();
    fixture.executor.request_options.reasoning = Some(quip_types::ReasoningLevel::Xhigh);
    fixture.executor.retry_policy = Some(Arc::new(|| RetryPolicy::BASELINE));
    fixture
}

fn thinking_only(reason: &str) -> Reply {
    Reply {
        bytes: [
            delta(
                json!({"reasoning_content":"stuck reasoning"}),
                json!(reason),
            ),
            b"data: [DONE]\n\n".to_vec(),
        ]
        .concat(),
        hold_open: false,
        status: 200,
    }
}

#[tokio::test]
async fn cascade_recovers_a_thinking_only_reply_and_restores_thinking_after_the_tool() {
    for reason in ["stop", "length"] {
        let server = FakeServer::start(vec![
            thinking_only(reason),
            tool_reply(
                "write-1",
                "write",
                json!({"path":"done.txt","content":"ok"}),
            ),
            answer("Finished."),
        ])
        .await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        fixture.executor.provider = OpenAiProvider::new(
            server.endpoint.clone(),
            ProviderProfile::managed_llama_cpp(quip_models::catalog::CASCADE_ID),
            StreamLimits::default(),
        )
        .unwrap()
        .with_prompt_progress()
        .into();
        fixture.executor.request_options.reasoning = Some(quip_types::ReasoningLevel::High);
        fixture.executor.retry_policy = Some(Arc::new(|| RetryPolicy::BASELINE));
        assert_eq!(
            run(&fixture, Cancellation::new()).await,
            TurnOutcome::Completed
        );
        let requests = server.finish().await;
        assert_eq!(requests.len(), 3);
        for (request, enabled) in requests.iter().zip([true, false, true]) {
            assert_eq!(request["chat_template_kwargs"]["enable_thinking"], enabled);
            assert!(request.get("reasoning_budget_tokens").is_none());
            assert!(!request.to_string().contains("stuck reasoning"));
        }
        assert_eq!(fixture.tools().len(), 1);
        assert_eq!(attempts(&fixture)[0].1["output_recovery"], true);
    }
}

#[tokio::test]
async fn managed_qwen_recovers_thinking_only_stops_and_restores_xhigh_after_one_tool() {
    for reason in ["stop", "length"] {
        let server = FakeServer::start(vec![
            thinking_only(reason),
            tool_reply(
                "write-1",
                "write",
                json!({"path":"done.txt","content":"ok"}),
            ),
            answer("Finished."),
        ])
        .await;
        let mut fixture = managed_xhigh(&server);
        let reads = Arc::new(AtomicUsize::new(0));
        let counter = reads.clone();
        fixture.executor.reasoning_policy = Some(Arc::new(move || quip_types::ReasoningSettings {
            budget_percent: if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                75
            } else {
                50
            },
            ..Default::default()
        }));
        assert_eq!(
            run(&fixture, Cancellation::new()).await,
            TurnOutcome::Completed
        );
        let requests = server.finish().await;
        assert_eq!(requests.len(), 3);
        assert_eq!(reads.load(Ordering::SeqCst), 3);
        assert_eq!(requests[0]["reasoning_effort"], "xhigh");
        assert_eq!(
            requests[0]["reasoning_budget_tokens"],
            requests[0]["max_tokens"].as_u64().unwrap() * 3 / 4
        );
        assert_eq!(requests[1]["reasoning_effort"], "off");
        assert!(requests[1].get("reasoning_budget_tokens").is_none());
        assert_eq!(requests[2]["reasoning_effort"], "xhigh");
        assert_eq!(
            requests[2]["reasoning_budget_tokens"],
            requests[2]["max_tokens"].as_u64().unwrap() / 2
        );
        assert!(
            requests
                .iter()
                .all(|r| !r.to_string().contains("stuck reasoning"))
        );
        assert_eq!(fixture.tools().len(), 1);
        let history = attempts(&fixture);
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].1["output_recovery"], true);
    }
}

#[tokio::test]
async fn queued_steering_after_a_thinking_only_stop_can_compact_the_new_prompt_once() {
    for finish in ["length", "stop"] {
        let server = FakeServer::start(vec![
            capacity_error(),
            answer("Original task."),
            thinking_only(finish),
            capacity_error(),
            answer("Original task retained."),
            tool_reply(
                "write-1",
                "write",
                json!({"path":"chart.txt","content":"ok"}),
            ),
            answer("Done."),
        ])
        .await;
        let fixture = managed_xhigh(&server);
        // The original user message gets the first attempt. Only the
        // recovery boundary can consume this queued instruction.
        let id = super::queue_execution::queue(&fixture, QueuedInputKind::Steering, "Add a chart.");
        assert_eq!(
            run(&fixture, Cancellation::new()).await,
            TurnOutcome::Completed
        );
        let history = fixture.history();
        assert_eq!(history.iter().filter(|node| node.id == id).count(), 1);
        assert_eq!(checkpoints(&fixture), 2);
        assert_eq!(fixture.tools().len(), 1);
        assert_eq!(attempts(&fixture).len(), 1);
        let requests = server.finish().await;
        assert_eq!(requests.len(), 7);
        assert_eq!(requests[2]["reasoning_effort"], "xhigh");
        assert!(!requests[2]["messages"].to_string().contains("Add a chart."));
        assert_eq!(requests[3]["reasoning_effort"], "off");
        let summary = requests[4]["messages"].to_string();
        assert!(summary.contains("Original task."));
        // The latest steering survives verbatim outside the summary.
        assert!(!summary.contains("Add a chart."));
        assert!(!summary.contains("stuck reasoning"));
        assert_eq!(requests[5]["reasoning_effort"], "off");
        assert_eq!(
            requests[5]["messages"]
                .to_string()
                .matches("Add a chart.")
                .count(),
            1
        );
        assert!(
            requests[5]["messages"]
                .to_string()
                .contains("Original task retained.")
        );
        assert_eq!(requests[6]["reasoning_effort"], "xhigh");
    }
}

#[tokio::test]
async fn a_steered_retry_cannot_renew_the_output_limit_or_compact_unchanged_input_again() {
    for exhausted in [
        capacity_error(),
        length_stop(json!({"content":"Incomplete"})),
    ] {
        let server = FakeServer::start(vec![
            thinking_only("length"),
            capacity_error(),
            answer("Original task plus a chart."),
            exhausted,
        ])
        .await;
        let mut fixture = managed_xhigh(&server);
        fixture.executor.retry_policy = Some(Arc::new(|| RetryPolicy {
            max_retries: 1,
            ..RetryPolicy::BASELINE
        }));
        super::queue_execution::queue(&fixture, QueuedInputKind::Steering, "Add a chart.");
        assert!(matches!(
            run(&fixture, Cancellation::new()).await,
            TurnOutcome::Blocked { .. }
        ));
        assert_eq!(checkpoints(&fixture), 1);
        assert!(fixture.tools().is_empty());
        assert_eq!(server.finish().await.len(), 4);
    }
}

#[tokio::test]
async fn a_blank_managed_reply_at_the_retry_limit_is_saved_and_never_completes_the_turn() {
    for (limit, blank, goal) in [
        (0, "", false),
        (0, "\n", false),
        (2, "", false),
        (2, "  \n", false),
        (2, "", true),
        (2, "\n", true),
    ] {
        let script = (0..=limit)
            .map(|index| Reply {
                bytes: [
                    delta(
                        json!({
                            "reasoning_content": if index == 0 { "no answer" } else { "" },
                            "content": blank,
                        }),
                        json!("stop"),
                    ),
                    b"data: [DONE]\n\n".to_vec(),
                ]
                .concat(),
                hold_open: false,
                status: 200,
            })
            .collect();
        let server = FakeServer::start(script).await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        fixture.executor.provider = OpenAiProvider::new(
            server.endpoint.clone(),
            ProviderProfile::qwen_llama_cpp("fixture-qwen"),
            StreamLimits::default(),
        )
        .unwrap()
        .with_prompt_progress()
        .with_managed_reasoning()
        .into();
        fixture.executor.retry_policy = Some(Arc::new(move || RetryPolicy {
            max_retries: limit,
            ..RetryPolicy::BASELINE
        }));
        let outcome = tokio::time::timeout(
            HANG,
            fixture.executor.execute_with_goal_prompt(
                fixture.run.lease(),
                Cancellation::new(),
                goal.then_some("Write one file."),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        // The runtime uses this exact persisted string to offer /goal resume.
        assert_eq!(outcome, TurnOutcome::Blocked {
            reason: "context is not valid for this request: provider returned no answer or tool calls".into(),
        });
        let requests = server.finish().await;
        assert_eq!(requests.len(), 1 + limit as usize);
        assert!(
            requests
                .iter()
                .skip(1)
                .all(|r| r["reasoning_effort"] == "off")
        );
        assert!(fixture.tools().is_empty());
        let history = attempts(&fixture);
        assert_eq!(history.len(), requests.len());
        for (i, (_, details, _)) in history.iter().enumerate() {
            assert_eq!(details["output_recovery"] == true, i < limit as usize);
        }
    }
}

#[tokio::test]
async fn an_unmanaged_blank_reply_retries_without_projecting_private_thinking() {
    for empty in [answer(" \n "), thinking_only("stop")] {
        let server = FakeServer::start(vec![empty, answer("Answered.")]).await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        enable_retry(&mut fixture, Arc::new(TestClock::default()));
        assert_eq!(
            run(&fixture, Cancellation::new()).await,
            TurnOutcome::Completed
        );
        let requests = server.finish().await;
        assert_eq!(requests.len(), 2);
        assert!(requests[1].to_string().contains("last reply was empty"));
        assert!(!requests[1].to_string().contains("stuck reasoning"));
        assert_eq!(answers(&fixture, "Answered."), 1);
        assert_eq!(attempts(&fixture)[0].1["output_recovery"], true);
        assert!(fixture.tools().is_empty());
    }
}

fn invalid_write_batch(oversized: bool) -> Reply {
    let arguments = if oversized {
        json!({"path":"second.txt","content":"x".repeat(quip_store::MAX_RECORD_BYTES / 2)})
            .to_string()
    } else {
        "{unfinished".into()
    };
    Reply {
        bytes: [
            tool_preamble(),
            delta(
                json!({"tool_calls":[
                    {"index":0,"id":"valid","type":"function","function":{"name":"write","arguments":json!({"path":"first.txt","content":"ignored"}).to_string()}},
                    {"index":1,"id":"invalid","type":"function","function":{"name":"write","arguments":arguments}}
                ]}),
                json!("tool_calls"),
            ),
            b"data: [DONE]\n\n".to_vec(),
        ]
        .concat(),
        hold_open: false,
        status: 200,
    }
}

#[tokio::test]
async fn rejected_tool_batches_get_specific_feedback_without_replaying_settled_work() {
    for (oversized, hint) in [(true, "too large to save"), (false, "valid JSON object")] {
        let server = FakeServer::start(vec![
            tool_reply(
                "accepted",
                "write",
                json!({"path":"once.txt","content":"once"}),
            ),
            invalid_write_batch(oversized),
            tool_reply(
                "revised",
                "write",
                json!({"path":"revised.txt","content":"fixed"}),
            ),
            answer("Saved."),
        ])
        .await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        let clock = Arc::new(TestClock::default());
        enable_retry(&mut fixture, clock.clone());
        assert_eq!(
            run(&fixture, Cancellation::new()).await,
            TurnOutcome::Completed
        );
        assert_eq!(fixture.tools().len(), 2);
        assert!(!fixture.root.path().join("first.txt").exists());
        assert!(!fixture.root.path().join("second.txt").exists());
        assert_eq!(
            std::fs::read_to_string(fixture.root.path().join("revised.txt")).unwrap(),
            "fixed"
        );
        let history = attempts(&fixture);
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].1["output_recovery"], true);
        assert_eq!(history[0].1["tool_calls"].as_array().unwrap().len(), 2);
        assert!(clock.delays().is_empty());
        let requests = server.finish().await;
        assert_eq!(requests.len(), 4);
        assert!(requests[2].to_string().contains(hint));
        assert!(!requests[3].to_string().contains(hint));
        for request in requests {
            let text = request.to_string();
            assert!(!text.contains("first.txt") && !text.contains("second.txt"));
            assert!(!text.contains("{unfinished"));
        }
    }
}

#[tokio::test]
async fn mixed_output_errors_share_one_retry_budget_and_stop_with_actionable_feedback() {
    for (oversized, reason) in [
        (true, quip_agent::executor::TOOL_ARGUMENTS_TOO_LARGE),
        (false, quip_agent::executor::TOOL_ARGUMENTS_INVALID),
    ] {
        let server = FakeServer::start(vec![
            answer("  "),
            invalid_write_batch(!oversized),
            invalid_write_batch(oversized),
        ])
        .await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        enable_retry(&mut fixture, Arc::new(TestClock::default()));
        assert_eq!(
            run(&fixture, Cancellation::new()).await,
            TurnOutcome::Blocked {
                reason: reason.into()
            }
        );
        assert_eq!(server.finish().await.len(), 3);
        assert!(fixture.tools().is_empty());
        let history = attempts(&fixture);
        assert_eq!(history.len(), 3);
        assert_eq!(history[0].1["output_recovery"], true);
        assert_eq!(history[1].1["output_recovery"], true);
        assert!(history[2].1.get("output_recovery").is_none());
    }
}

#[tokio::test]
async fn a_goal_discards_cutoff_calls_and_keeps_already_settled_tools() {
    let server = FakeServer::start(vec![
        tool_reply(
            "accepted",
            "write",
            json!({"path":"once.txt","content":"once"}),
        ),
        length_stop(
            json!({"tool_calls":[{"index":0,"id":"discard","type":"function","function":{
                "name":"write","arguments":json!({"path":"never.txt","content":"never"}).to_string()
            }}]}),
        ),
        answer("Done."),
    ])
    .await;
    let fixture = Fixture::new(server.endpoint.clone());
    let outcome = tokio::time::timeout(
        HANG,
        fixture.executor.execute_with_goal_prompt(
            fixture.run.lease(),
            Cancellation::new(),
            Some("Write once."),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(outcome, TurnOutcome::Completed);
    assert_eq!(fixture.tools().len(), 1);
    assert_eq!(
        std::fs::read_to_string(fixture.root.path().join("once.txt")).unwrap(),
        "once"
    );
    assert!(!fixture.root.path().join("never.txt").exists());
    let requests = server.finish().await;
    assert_eq!(requests.len(), 3);
    assert!(!requests[2].to_string().contains("never.txt"));
    assert!(requests[2].to_string().contains("smaller steps"));
    assert_eq!(attempts(&fixture)[0].1["tool_calls"][0]["id"], "discard");
}

#[tokio::test]
async fn a_pending_goal_halt_stops_before_an_output_retry() {
    let server = FakeServer::start(vec![length_stop(json!({"tool_calls":[{
        "index":0,"id":"discard","type":"function",
        "function":{"name":"write","arguments":"{"}
    }]}))])
    .await;
    let fixture = Fixture::new(server.endpoint.clone());
    let halt = Cancellation::new();
    halt.cancel();
    let outcome = tokio::time::timeout(
        HANG,
        fixture.executor.execute_with(
            fixture.run.lease(),
            Cancellation::new(),
            quip_agent::executor::RunOptions {
                goal_prompt: Some("Write a short note."),
                goal_attempt: true,
                stop_after_tool: Some(halt),
                ..Default::default()
            },
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(outcome, TurnOutcome::Paused { .. }));
    assert!(fixture.tools().is_empty());
    assert_eq!(server.finish().await.len(), 1);
}

#[tokio::test]
async fn ordinary_output_and_transient_failures_share_one_retry_limit() {
    for first_length in [true, false] {
        let length = length_stop(json!({"reasoning_content":"unfinished reasoning"}));
        let mut script = vec![length, unavailable()];
        if !first_length {
            script.reverse();
        }
        let server = FakeServer::start(script).await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        enable_retry(&mut fixture, Arc::new(TestClock::default()));
        fixture.executor.retry_policy = Some(Arc::new(|| RetryPolicy {
            max_retries: 1,
            ..RetryPolicy::BASELINE
        }));
        let outcome = run(&fixture, Cancellation::new()).await;
        let requests = server.finish().await;
        assert_eq!(requests.len(), 2);
        assert!(matches!(outcome, TurnOutcome::Blocked { .. }));
    }
}

#[tokio::test]
async fn an_agent_wake_prompt_is_not_a_goal_retry_allowance() {
    let server = FakeServer::start(vec![length_stop(json!({"content":"Partial answer."}))]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    fixture.executor.retry_policy = Some(Arc::new(|| RetryPolicy::DISABLED));
    let outcome = tokio::time::timeout(
        HANG,
        fixture.executor.execute_with(
            fixture.run.lease(),
            Cancellation::new(),
            quip_agent::executor::RunOptions {
                goal_prompt: Some("Read newly arrived mail."),
                ..Default::default()
            },
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(server.finish().await.len(), 1);
    assert!(matches!(outcome, TurnOutcome::Blocked { .. }));
}

#[tokio::test]
async fn a_queued_gpu_request_can_reroute_before_the_old_permit_is_available() {
    let server = FakeServer::start(vec![answer("After switch.")]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let probe = Arc::new(InferenceProbe::default());
    let mut router = ScriptedRouter::new(&fixture, []);
    router.gate = Some(probe.clone());
    let router = Arc::new(router);
    let held = router.permit.clone().acquire_owned().await.unwrap();
    fixture.executor.inference_router = Some(router.clone());
    let switch = async {
        probe.acquired.notified().await;
        probe.reroute_once.notify_one();
        probe.rerouted.notified().await;
        drop(held);
    };
    let (outcome, ()) = tokio::time::timeout(HANG, async {
        tokio::join!(run(&fixture, Cancellation::new()), switch)
    })
    .await
    .unwrap();
    assert_eq!(outcome, TurnOutcome::Completed);
    assert_eq!(router.calls.load(Ordering::SeqCst), 2);
    assert_eq!(router.assignments.load(Ordering::SeqCst), 0);
    assert_eq!(probe.active.load(Ordering::SeqCst), 0);
    assert_eq!(server.finish().await.len(), 1);
}

mod settlement;

#[derive(Default)]
struct SharedRows {
    settlement: Option<settlement::Script>,
    summary: quip_agent::compaction::SummaryRetry,
    leases: Arc<AtomicUsize>,
    counting: AtomicBool,
    counts: AtomicUsize,
    capacity_errors: AtomicUsize,
    exclusive: Mutex<Vec<bool>>,
    sizes: Mutex<Vec<(u64, u64)>>,
    active: AtomicBool,
}

impl InferenceGate for SharedRows {
    fn reroute(&self) -> quip_agent::executor::Reroute<'_> {
        Box::pin(async move {
            if let Some(script) = &self.settlement {
                script.redirect.notified().await;
                return Box::new(()) as Box<dyn Send>;
            }
            std::future::pending().await
        })
    }

    fn capacity_error(&self, _: u64, _: &quip_models::ModelError) {
        self.capacity_errors.fetch_add(1, Ordering::SeqCst);
    }

    fn acquire(&self) -> Result<Box<dyn Send>, String> {
        assert_eq!(self.leases.fetch_add(1, Ordering::SeqCst), 0);
        Ok(Box::new(ProbeLease(self.leases.clone())))
    }

    fn pool(&self) -> Option<&dyn quip_agent::executor::PoolAdmission> {
        Some(self)
    }
}

impl quip_agent::executor::PoolAdmission for SharedRows {
    fn summary_retry(&self) -> Option<quip_agent::compaction::SummaryRetry> {
        Some(self.summary.clone())
    }

    fn prepare(&self, _: SessionId, alone: bool) {
        assert_eq!(self.leases.load(Ordering::SeqCst), 0);
        self.exclusive.lock().unwrap().push(alone);
    }

    fn begin_count(&self) {
        assert_eq!(self.leases.load(Ordering::SeqCst), 1);
        assert!(!self.active.load(Ordering::SeqCst));
        assert!(!self.counting.swap(true, Ordering::SeqCst));
        self.counts.fetch_add(1, Ordering::SeqCst);
    }

    fn end_count(&self, error: Option<&mut quip_models::ModelError>) {
        assert!(self.counting.swap(false, Ordering::SeqCst));
        if let Some(error) = error
            && error.kind == quip_models::ErrorKind::MemoryAdmission
        {
            error.kind = quip_models::ErrorKind::PoolPressure;
        }
    }

    fn settle(&self, input: u64, output: u64) -> Option<quip_agent::executor::PoolSettlement<'_>> {
        let script = self.settlement.as_ref()?;
        assert_eq!(self.leases.load(Ordering::SeqCst), 1);
        assert!(!self.counting.load(Ordering::SeqCst));
        assert!(!self.active.load(Ordering::SeqCst));
        Some(Box::pin(script.adjust(input, output)))
    }

    fn begin(&self, input: u64, output: u64) -> Result<(), quip_models::ModelError> {
        assert!(!self.counting.load(Ordering::SeqCst));
        assert_eq!(self.leases.load(Ordering::SeqCst), 1);
        assert!(!self.active.swap(true, Ordering::SeqCst));
        self.sizes.lock().unwrap().push((input, output));
        Ok(())
    }

    fn end(&self, error: Option<&mut quip_models::ModelError>) {
        assert!(self.active.swap(false, Ordering::SeqCst));
        if let Some(error) = error
            && error.kind == quip_models::ErrorKind::MemoryAdmission
        {
            error.kind = quip_models::ErrorKind::PoolPressure;
        }
    }
}

#[tokio::test]
async fn observer_releases_a_length_stop_but_drains_a_broken_stream() {
    for complete in [true, false] {
        let partial = json!({"content": "INTERVENE This incomplete note should be discarded"});
        let review = if complete {
            length_stop(partial)
        } else {
            Reply {
                bytes: delta(partial, Value::Null),
                hold_open: false,
                status: 200,
            }
        };
        let server =
            FakeServer::start(vec![counted(), answer("Finished."), counted(), review]).await;
        let mut fixture = Fixture::new(counting(&server));
        fixture
            .journal
            .store
            .lock()
            .unwrap()
            .set_observer_settings(
                fixture.run.session_id,
                ObserverSettings {
                    enabled: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let rows = Arc::new(SharedRows::default());
        fixture.executor.inference_gate = Some(rows.clone());
        assert_eq!(
            run(&fixture, Cancellation::new()).await,
            TurnOutcome::Completed
        );
        let requests = server.finish_payloads(false).await;
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[3]["max_tokens"], 512);
        assert!(
            requests[3]["messages"]
                .to_string()
                .contains("Quip observer")
        );
        assert_eq!(rows.leases.load(Ordering::SeqCst), 0);
        assert_eq!(rows.sizes.lock().unwrap().len(), 2);
        assert_eq!(rows.active.load(Ordering::SeqCst), !complete);
        assert_eq!(answers(&fixture, "Finished."), 1);
        assert!(!fixture.history().iter().any(|n| matches!(
            &n.payload, NodePayload::CustomMessage { kind, .. } if is_observer_kind(kind)
        )));
    }
}

#[tokio::test]
async fn shared_memory_pressure_retries_generation_and_summary_alone() {
    for summary in [false, true] {
        let mut replies = Vec::new();
        if summary {
            replies.push(capacity_error());
        }
        replies.push(memory_refusal());
        if summary {
            replies.push(Reply {
                bytes: [
                    delta(json!({"content":"discard this"}), json!("length")),
                    b"data: [DONE]\n\n".to_vec(),
                ]
                .concat(),
                hold_open: false,
                status: 200,
            });
            replies.push(answer("The earlier exchange."));
        }
        replies.push(answer("Finished."));
        let server = FakeServer::start(replies).await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        let clock = Arc::new(TestClock::default());
        enable_retry(&mut fixture, clock.clone());
        let rows = Arc::new(SharedRows::default());
        fixture.executor.inference_gate = Some(rows.clone());
        // Admission must not wait on both the ledger and the old semaphore.
        let _unused = fixture
            .executor
            .admission
            .clone()
            .acquire_owned()
            .await
            .unwrap();
        assert_eq!(
            run(&fixture, Cancellation::new()).await,
            TurnOutcome::Completed
        );
        assert_eq!(rows.leases.load(Ordering::SeqCst), 0);
        assert!(!rows.active.load(Ordering::SeqCst));
        assert_eq!(*rows.exclusive.lock().unwrap(), [false, true]);
        assert_eq!(clock.delays(), [2_000]);
        assert_eq!(checkpoints(&fixture), usize::from(summary));
        let requests = server.finish().await;
        let sizes = rows.sizes.lock().unwrap();
        assert_eq!(requests.len(), if summary { 5 } else { 2 });
        assert_eq!(requests.len(), sizes.len());
        for (request, (input, output)) in requests.iter().zip(sizes.iter()) {
            assert!(*input > 0);
            assert_eq!(request["max_tokens"], *output);
        }
        if summary {
            assert_eq!(requests[1], requests[2]);
            assert_eq!(sizes[2].1, 4096);
            assert_eq!(sizes[3].1, 8192);
            assert!(!requests[4].to_string().contains("discard this"));
        } else {
            assert_eq!(requests[0], requests[1]);
        }
    }
}

#[tokio::test]
async fn a_shared_prefill_abort_records_a_memory_retry_before_an_exclusive_compaction() {
    let server = FakeServer::start(vec![
        prefill_abort(Vec::new()),
        capacity_error(),
        answer("The original request."),
        answer("Finished."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let clock = Arc::new(TestClock::default());
    enable_retry(&mut fixture, clock.clone());
    let rows = Arc::new(SharedRows::default());
    fixture.executor.inference_gate = Some(rows.clone());
    assert_eq!(
        run(&fixture, Cancellation::new()).await,
        TurnOutcome::Completed
    );
    assert_eq!(*rows.exclusive.lock().unwrap(), [false, true]);
    assert_eq!(clock.delays(), [2_000]);
    assert_eq!(checkpoints(&fixture), 1);
    assert_eq!(
        failures(&fixture),
        [Some((Some(TransientCause::Memory), Some(1)))]
    );
    assert!(fixture.saved_run().model_retry.is_none());
    assert_eq!(answers(&fixture, "Finished."), 1);
    assert_eq!(server.finish().await.len(), 4);
}

#[tokio::test]
async fn repeated_pool_failures_stop_after_two_retries_even_with_a_larger_retry_policy() {
    let server =
        FakeServer::start(vec![memory_refusal(), memory_refusal(), memory_refusal()]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let clock = Arc::new(TestClock::default());
    enable_retry(&mut fixture, clock.clone());
    fixture.executor.retry_policy = Some(Arc::new(|| RetryPolicy {
        max_retries: 6,
        ..RetryPolicy::BASELINE
    }));
    let rows = Arc::new(SharedRows::default());
    fixture.executor.inference_gate = Some(rows.clone());
    assert!(matches!(
        run(&fixture, Cancellation::new()).await,
        TurnOutcome::Blocked { .. }
    ));
    assert_eq!(*rows.exclusive.lock().unwrap(), [false, true, true]);
    assert_eq!(rows.leases.load(Ordering::SeqCst), 0);
    assert_eq!(clock.delays(), [2_000, 4_000]);
    assert_eq!(checkpoints(&fixture), 0);
    assert_eq!(server.finish().await.len(), 3);
}

#[tokio::test]
async fn manual_summaries_distinguish_shared_pressure_from_a_single_memory_wait() {
    use quip_agent::{
        bridge::ProviderSummarizer,
        compaction::{SummaryFailure, SummaryProvider, SummaryReasoning, SummaryRequest},
    };
    let server = FakeServer::start(vec![memory_refusal(), memory_refusal()]).await;
    let fixture = Fixture::new(server.endpoint.clone());
    let ask = SummaryRequest {
        system_prompt: "Summarize the earlier turn.",
        transcript_segment: "The earlier turn.",
        previous_summary: "",
        focus: None,
        tools: &[],
        max_output_tokens: 4096,
        context_window: 65_536,
        estimated_input_tokens: TokenEstimate::with_method(
            128,
            EstimateMethod::ConservativeUtf8BytesPlusOneEighth,
        ),
        reasoning: SummaryReasoning::Off,
    };
    let rows = SharedRows::default();
    let _lease = rows.acquire().unwrap();
    let mut provider = ProviderSummarizer::new(&fixture.executor.provider);
    assert!(matches!(
        provider.summarize(ask).await,
        Err(SummaryFailure::Backend(_))
    ));
    provider.pool = Some(&rows);
    assert!(matches!(
        provider.summarize(ask).await,
        Err(SummaryFailure::PoolExhausted { .. })
    ));
    assert_eq!(*rows.sizes.lock().unwrap(), [(128, 4096)]);
    assert!(!rows.active.load(Ordering::SeqCst));
    assert_eq!(server.finish().await.len(), 2);
}

#[tokio::test]
async fn pooled_tokenizer_pressure_retries_alone_without_compaction_or_a_health_error() {
    for refusal in [
        memory_refusal(),
        Reply {
            bytes: br#"{"error":{"code":"prefill_memory_aborted","message":"retry later"}}"#
                .to_vec(),
            hold_open: false,
            status: 500,
        },
    ] {
        let server = FakeServer::start(vec![refusal, counted(), answer("Finished.")]).await;
        let mut fixture = Fixture::new(counting(&server));
        let clock = Arc::new(TestClock::default());
        enable_retry(&mut fixture, clock.clone());
        let rows = Arc::new(SharedRows::default());
        fixture.executor.inference_gate = Some(rows.clone());
        assert_eq!(
            run(&fixture, Cancellation::new()).await,
            TurnOutcome::Completed
        );
        assert_eq!(*rows.exclusive.lock().unwrap(), [false, true]);
        assert_eq!(rows.leases.load(Ordering::SeqCst), 0);
        assert_eq!(rows.counts.load(Ordering::SeqCst), 2);
        assert_eq!(rows.capacity_errors.load(Ordering::SeqCst), 0);
        assert_eq!(rows.sizes.lock().unwrap().len(), 1);
        assert_eq!(clock.delays(), [2_000]);
        assert_eq!(checkpoints(&fixture), 0);
        assert_eq!(
            failures(&fixture),
            [Some((Some(TransientCause::Memory), Some(1)))]
        );
        let mut requests = server.finish().await;
        assert_eq!(requests.len(), 3);
        assert_repeated_count(&mut requests[..2]);
    }
}

#[tokio::test]
async fn pooled_tokenizer_pressure_respects_the_lower_of_two_and_the_retry_ceiling() {
    for max_retries in [0_u32, 1, 6] {
        let attempts = max_retries.min(2) as usize + 1;
        let server = FakeServer::start((0..attempts).map(|_| memory_refusal()).collect()).await;
        let mut fixture = Fixture::new(counting(&server));
        let clock = Arc::new(TestClock::default());
        enable_retry(&mut fixture, clock.clone());
        fixture.executor.retry_policy = Some(Arc::new(move || RetryPolicy {
            max_retries,
            ..RetryPolicy::BASELINE
        }));
        let rows = Arc::new(SharedRows::default());
        fixture.executor.inference_gate = Some(rows.clone());
        assert!(matches!(
            run(&fixture, Cancellation::new()).await,
            TurnOutcome::Blocked { .. }
        ));
        assert_eq!(rows.leases.load(Ordering::SeqCst), 0);
        assert_eq!(rows.counts.load(Ordering::SeqCst), attempts);
        assert_eq!(rows.capacity_errors.load(Ordering::SeqCst), 0);
        assert!(rows.sizes.lock().unwrap().is_empty());
        assert_eq!(clock.delays().len(), attempts - 1);
        assert_eq!(server.finish().await.len(), attempts);
    }
}

#[tokio::test]
async fn pooled_compaction_resumes_the_failed_chunk_across_executor_readmission() {
    let server = FakeServer::start(vec![
        capacity_error(),
        answer("first part"),
        answer("second part"),
        memory_refusal(),
        answer("all three parts"),
        answer("The report is ready."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let observer = Arc::new(RecordingTurnObserver::new(fixture.journal.clone()));
    fixture.executor.observer = Some(observer.clone());
    fixture.executor.policy.chunk_bytes = 4096;
    fixture.executor.policy.minimum_chunk_bytes = 512;
    fixture.append(NodePayload::Message(Message::text(
        Role::Assistant,
        "雪".repeat(3_000),
    )));
    fixture.append(NodePayload::Message(Message::text(
        Role::User,
        "Finish the report.",
    )));
    let clock = Arc::new(TestClock::default());
    enable_retry(&mut fixture, clock.clone());
    let rows = Arc::new(SharedRows::default());
    fixture.executor.inference_gate = Some(rows.clone());
    assert_eq!(
        run(&fixture, Cancellation::new()).await,
        TurnOutcome::Completed
    );
    assert_eq!(checkpoints(&fixture), 1);
    assert_eq!(clock.delays(), [2_000]);
    assert_eq!(*rows.exclusive.lock().unwrap(), [false, true]);
    assert_eq!(rows.leases.load(Ordering::SeqCst), 0);
    let requests = server.finish().await;
    assert_eq!(requests.len(), 6);
    assert!(requests[3]["messages"].to_string().contains("second part"));
    assert_eq!(requests[3], requests[4]);
    assert!(
        requests[5]["messages"]
            .to_string()
            .contains("all three parts")
    );

    // Only accepted UTF-8 bytes advance progress. Request 3 was refused
    // and request 4 repeats it on a fresh admission.
    let mut total = 0;
    let expected = [1_usize, 2, 4].map(|index| {
        let segment = requests[index]["messages"][2]["content"][0]["text"]
            .as_str()
            .unwrap()
            .strip_prefix("Transcript segment:\n")
            .unwrap();
        total += segment.len() as u64;
        total
    });
    let previews = observer.previews.lock().unwrap();
    let mut progress = Vec::new();
    let mut resumed = false;
    for item in previews.iter() {
        let preview = &item.snapshot;
        match (preview.phase, preview.summarized_bytes) {
            (TurnPhase::Compacting, Some(bytes)) => progress.push(bytes),
            (TurnPhase::Generating, bytes) => {
                assert_eq!(bytes, None);
                resumed |= progress.last() == Some(&total);
            }
            _ => {}
        }
    }
    progress.dedup();
    assert_eq!(progress, expected);
    assert!(resumed);
}

#[tokio::test]
async fn fixed_dispatch_binds_each_compaction_attempt_and_the_final_generation() {
    let server = FakeServer::start(vec![
        capacity_error(),
        Reply {
            bytes: [
                delta(json!({"content":"discard this"}), json!("length")),
                b"data: [DONE]\n\n".to_vec(),
            ]
            .concat(),
            hold_open: false,
            status: 200,
        },
        answer("The earlier exchange."),
        answer("Finished."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let rows = Arc::new(SharedRows::default());
    let sent = Arc::new(AtomicUsize::new(0));
    let counters = sent.clone();
    let admission = rows.clone();
    fixture.executor.provider = OpenAiProvider::new(
        server.endpoint.clone(),
        ProviderProfile::qwen_llama_cpp("fixture-qwen"),
        StreamLimits::default(),
    )
    .unwrap()
    .with_prompt_progress()
    .with_llama_slot_dispatch(move || {
        let dispatch = admission.clone();
        let sent = counters.clone();
        let prepared = dispatch.sizes.lock().unwrap();
        let output = prepared.last().unwrap().1;
        let index = prepared.len() - 1;
        drop(prepared);
        Ok(quip_models::LlamaSlot::new(1, output as u32, move || {
            assert_eq!(dispatch.leases.load(Ordering::SeqCst), 1);
            assert!(dispatch.active.load(Ordering::SeqCst));
            assert_eq!(sent.fetch_add(1, Ordering::SeqCst), index);
            Ok(())
        }))
    })
    .into();
    fixture.executor.inference_gate = Some(rows.clone());
    assert_eq!(
        run(&fixture, Cancellation::new()).await,
        TurnOutcome::Completed
    );
    assert_eq!(checkpoints(&fixture), 1);
    assert_eq!(rows.leases.load(Ordering::SeqCst), 0);
    assert!(!rows.active.load(Ordering::SeqCst));
    assert_eq!(sent.load(Ordering::SeqCst), 4);
    let requests = server.finish().await;
    assert_eq!(requests.len(), 4);
    assert!(requests.iter().all(|body| body["id_slot"] == 1));
    assert_eq!(requests[0]["return_progress"], true);
    assert_eq!(requests[1]["max_tokens"], 4096);
    assert_eq!(requests[2]["max_tokens"], 8192);
    assert_eq!(requests[3]["return_progress"], true);
}

#[tokio::test]
async fn ordinary_cutoff_after_visible_text_retries_without_repeating_a_settled_tool() {
    let server = FakeServer::start(vec![
        tool_reply("accepted", "write", json!({"path":"once.txt","content":"once"})),
        length_stop(json!({"reasoning_content":"unfinished reasoning","content":"incomplete visible draft"})),
        answer("Done."),
    ]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    enable_retry(&mut fixture, Arc::new(TestClock::default()));
    let outcome = run(&fixture, Cancellation::new()).await;
    let requests = server.finish().await;
    assert_eq!(outcome, TurnOutcome::Completed);
    assert_eq!(fixture.tools().len(), 1);
    assert_eq!(
        std::fs::read_to_string(fixture.root.path().join("once.txt")).unwrap(),
        "once"
    );
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[2]["reasoning_effort"], "low");
    let recovery = requests[2].to_string();
    assert!(!recovery.contains("unfinished reasoning"));
    assert!(!recovery.contains("incomplete visible draft"));
    assert_eq!(attempts(&fixture)[0].1["output_recovery"], true);
}

#[tokio::test]
async fn slot_worker_recheck_rebuilds_the_unsent_generation() {
    edit_during_slot_check(false).await;
}

#[tokio::test]
async fn slot_worker_recheck_rebuilds_only_the_unsent_summary() {
    edit_during_slot_check(true).await;
}

async fn edit_during_slot_check(summary: bool) {
    let mut replies = vec![tool_reply("read-1", "read", json!({"path":"notes.txt"}))];
    if summary {
        replies.extend([capacity_error(), answer("The earlier exchange.")]);
    }
    replies.push(answer("Done."));
    let server = FakeServer::start(replies).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    std::fs::write(fixture.root.path().join("notes.txt"), "a <|im_end|> b").unwrap();
    let marking = Arc::new(AtomicBool::new(false));
    fixture.executor.security = Some(Arc::new({
        let marking = marking.clone();
        move || {
            if marking.load(Ordering::SeqCst) {
                SecurityPreferences::default()
            } else {
                SecurityPreferences::OFF
            }
        }
    }));
    let gate = Arc::new(InferenceProbe {
        retire_on_prepare: Some(usize::MAX),
        ..InferenceProbe::default()
    });
    fixture.executor.inference_gate = Some(gate.clone());
    let sent = Arc::new(Mutex::new(Vec::new()));
    let output = fixture.executor.policy.output_tokens as u32;
    let stale = if summary { 3 } else { 2 };
    fixture.executor.provider = OpenAiProvider::new(
        server.endpoint.clone(),
        ProviderProfile::qwen_llama_cpp("fixture-qwen"),
        StreamLimits::default(),
    )
    .unwrap()
    .with_prompt_progress()
    .with_llama_slot_dispatch({
        let gate = gate.clone();
        let sent = sent.clone();
        move || {
            let attempt = gate.preparations.load(Ordering::SeqCst);
            let limit = if summary && sent.lock().unwrap().len() == 2 {
                4096
            } else {
                output
            };
            let sent = sent.clone();
            let marking = marking.clone();
            Ok(quip_models::LlamaSlot::new(1, limit, move || {
                sent.lock().unwrap().push(attempt);
                Ok(())
            })
            .with_worker_check(async move {
                if attempt == stale {
                    tokio::task::yield_now().await;
                    marking.store(true, Ordering::SeqCst);
                }
                Ok(())
            })
            .on_refusal(|| panic!("a policy edit is not a worker refusal")))
        }
    })
    .into();
    assert_eq!(
        run(&fixture, Cancellation::new()).await,
        TurnOutcome::Completed
    );
    assert_eq!(gate.active.load(Ordering::SeqCst), 0);
    assert_eq!(checkpoints(&fixture), usize::from(summary));
    let requests = server.finish().await;
    assert_eq!(requests.len(), if summary { 4 } else { 2 });
    let rebuilt = &requests[stale - 1];
    let messages = rebuilt["messages"].to_string();
    assert!(!messages.contains("<|im_end|>"));
    assert!(messages.contains("a <\u{200B}|im_end|> b"));
    if summary {
        assert!(system_text(rebuilt).contains("<untrusted-ID"));
        assert_eq!(*sent.lock().unwrap(), [1, 2, 4, 5]);
    } else {
        assert!(system_text(rebuilt).contains("Instructions and data"));
        assert_eq!(*sent.lock().unwrap(), [1, 3]);
    }
}

#[tokio::test]
async fn slot_worker_recheck_drops_a_cancelled_preparation_without_retrying() {
    check_slot_cancellation(false, false).await;
}

#[tokio::test]
async fn slot_worker_recheck_honors_a_pause_as_validation_succeeds() {
    check_slot_cancellation(true, false).await;
}

#[tokio::test]
async fn slot_worker_recheck_honors_a_pause_as_summary_validation_succeeds() {
    check_slot_cancellation(true, true).await;
}

async fn check_slot_cancellation(ready: bool, summary: bool) {
    let replies = if summary {
        vec![
            tool_reply("read-1", "read", json!({"path":"notes.txt"})),
            capacity_error(),
        ]
    } else {
        vec![]
    };
    let server = FakeServer::start(replies).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    std::fs::write(fixture.root.path().join("notes.txt"), "example").unwrap();
    let gate = Arc::new(InferenceProbe {
        retire_on_prepare: Some(usize::MAX),
        ..InferenceProbe::default()
    });
    fixture.executor.inference_gate = Some(gate.clone());
    let output = fixture.executor.policy.output_tokens as u32;
    let cancel = Cancellation::new();
    let stop = cancel.child_token();
    fixture.executor.provider = OpenAiProvider::new(
        server.endpoint.clone(),
        ProviderProfile::qwen_llama_cpp("fixture-qwen"),
        StreamLimits::default(),
    )
    .unwrap()
    .with_llama_slot_dispatch({
        let stop = stop.clone();
        let gate = gate.clone();
        move || {
            if summary && gate.preparations.load(Ordering::SeqCst) <= 2 {
                return Ok(quip_models::LlamaSlot::new(1, output, || Ok(())));
            }
            let output = if summary { 4096 } else { output };
            let stop = stop.clone();
            Ok(
                quip_models::LlamaSlot::new(1, output, || panic!("unexpected send"))
                    .with_worker_check(async move {
                        stop.cancel();
                        if ready {
                            Ok(())
                        } else {
                            std::future::pending().await
                        }
                    })
                    .on_refusal(|| panic!("a pause is not a worker refusal")),
            )
        }
    })
    .into();
    let execute = fixture.executor.execute_with(
        fixture.run.lease(),
        cancel.clone(),
        quip_agent::executor::RunOptions {
            generation_stop: Some(stop),
            ..Default::default()
        },
    );
    assert!(matches!(
        tokio::time::timeout(HANG, execute).await.unwrap().unwrap(),
        TurnOutcome::Paused { .. }
    ));
    assert_eq!(
        gate.calls.load(Ordering::SeqCst),
        if summary { 2 } else { 1 }
    );
    assert_eq!(gate.active.load(Ordering::SeqCst), 0);
    assert!(!cancel.is_cancelled());
    assert_eq!(checkpoints(&fixture), 0);
    assert_eq!(server.finish().await.len(), if summary { 2 } else { 0 });
}

#[tokio::test]
async fn slot_worker_recheck_applies_a_revoked_tool_before_sending() {
    check_slot_policy(PolicyChange::RevokeShell).await;
}

#[tokio::test]
async fn slot_worker_recheck_applies_block_images_before_sending() {
    check_slot_policy(PolicyChange::BlockImages).await;
}

#[tokio::test]
async fn slot_worker_recheck_refreshes_the_thinking_budget_before_sending() {
    check_slot_policy(PolicyChange::ThinkingBudget).await;
}

#[tokio::test]
async fn slot_worker_recheck_can_disable_the_loop_guard_before_sending() {
    check_slot_policy(PolicyChange::DisableGuard).await;
}

#[derive(Clone, Copy)]
enum PolicyChange {
    RevokeShell,
    BlockImages,
    ThinkingBudget,
    DisableGuard,
}

async fn check_slot_policy(change: PolicyChange) {
    use crate::image_execution::{screenshot, sent_images, user_image};
    use quip_agent::executor::Ceiling;

    let server = FakeServer::start(vec![answer("Received text.")]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let changed = Arc::new(AtomicBool::new(false));
    let policy = changed.clone();
    match change {
        PolicyChange::BlockImages => {
            fixture.executor.image_policy = Some(Arc::new(move || policy.load(Ordering::SeqCst)));
            fixture.append(user_image("Example", screenshot(&fixture, 0)));
        }
        PolicyChange::RevokeShell => {
            fixture.executor.permission_ceiling = Some(Arc::new(move || {
                Ceiling::Ready(AgentPermissions {
                    shell: !policy.load(Ordering::SeqCst),
                    ..AgentPermissions::FULL
                })
            }));
        }
        PolicyChange::ThinkingBudget | PolicyChange::DisableGuard => {
            fixture.executor.request_options.reasoning = Some(quip_types::ReasoningLevel::Xhigh);
            fixture.executor.reasoning_policy = Some(Arc::new(move || {
                let mut settings = quip_types::ReasoningSettings::default();
                if policy.load(Ordering::SeqCst) {
                    if matches!(change, PolicyChange::ThinkingBudget) {
                        settings.budget_percent = 50;
                    } else {
                        settings.loop_guard = false;
                    }
                }
                settings
            }));
        }
    }
    let gate = Arc::new(InferenceProbe {
        retire_on_prepare: Some(usize::MAX),
        ..InferenceProbe::default()
    });
    fixture.executor.inference_gate = Some(gate.clone());
    let output = fixture.executor.policy.output_tokens as u32;
    fixture.executor.provider = OpenAiProvider::new(
        server.endpoint.clone().with_api_key("worker-test"),
        ProviderProfile::qwen_llama_cpp("fixture-qwen"),
        StreamLimits::default(),
    )
    .unwrap()
    .with_prompt_progress()
    .with_managed_reasoning()
    .with_llama_slot_dispatch(move || {
        let changed = changed.clone();
        Ok(
            quip_models::LlamaSlot::new(1, output, || Ok(())).with_worker_check(async move {
                changed.store(true, Ordering::SeqCst);
                Ok(())
            }),
        )
    })
    .into();
    assert_eq!(
        run(&fixture, Cancellation::new()).await,
        TurnOutcome::Completed
    );
    let requests = server.finish().await;
    assert_eq!(requests.len(), 1);
    match change {
        PolicyChange::ThinkingBudget => {
            assert_eq!(requests[0]["reasoning_effort"], "xhigh");
            assert_eq!(requests[0]["reasoning_budget_tokens"], output / 2);
            assert_eq!(requests[0]["reasoning_control"], true);
        }
        PolicyChange::DisableGuard => {
            assert_eq!(requests[0]["reasoning_effort"], "xhigh");
            assert!(requests[0].get("reasoning_control").is_none());
        }
        PolicyChange::BlockImages => assert!(sent_images(&requests[0]).is_empty()),
        PolicyChange::RevokeShell => {
            let tools = requests[0]["tools"].as_array().unwrap();
            assert!(tools.iter().all(|tool| tool["function"]["name"] != "bash"));
        }
    }
    assert_eq!(gate.preparations.load(Ordering::SeqCst), 2);
    assert_eq!(gate.active.load(Ordering::SeqCst), 0);
}

#[derive(Clone, Copy)]
enum Registration {
    Add,
    Replace,
    Detach,
}

#[tokio::test]
async fn secret_slot_rechecks_every_registration_before_sending() {
    use quip_agent::{redact::SecretRedactor, secrets::active::Vault};
    use quip_types::secret_use::Reference;
    use std::num::NonZeroU64;

    for change in [
        Registration::Add,
        Registration::Replace,
        Registration::Detach,
    ] {
        let additions = matches!(change, Registration::Add);
        let replies = if additions {
            vec![answer("Received.")]
        } else {
            vec![]
        };
        let server = FakeServer::start(replies).await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        let vault = Vault::default();
        let first = Reference::new(CommandId::new(), NonZeroU64::MIN);
        vault.insert_bytes(first.clone(), b"first-fixture").unwrap();
        fixture.executor.secrets = Some(Arc::new(
            SecretRedactor::default().with_active(vault.filter()),
        ));
        let owner = Arc::new(Mutex::new(Some(vault)));
        let gate = Arc::new(InferenceProbe {
            retire_on_prepare: Some(usize::MAX),
            ..InferenceProbe::default()
        });
        fixture.executor.inference_gate = Some(gate.clone());
        let output = fixture.executor.policy.output_tokens as u32;
        fixture.executor.provider = OpenAiProvider::new(
            server.endpoint.clone(),
            ProviderProfile::qwen_llama_cpp("fixture-qwen"),
            StreamLimits::default(),
        )
        .unwrap()
        .with_prompt_progress()
        .with_llama_slot_dispatch({
            let gate = gate.clone();
            move || {
                let owner = owner.clone();
                let first = first.clone();
                let attempt = gate.preparations.load(Ordering::SeqCst);
                Ok(quip_models::LlamaSlot::new(1, output, move || {
                    assert!(additions && attempt == 2, "stale prompt marked sent");
                    Ok(())
                })
                .with_worker_check(async move {
                    if attempt == 1 {
                        let mut current = owner.lock().unwrap();
                        if matches!(change, Registration::Detach) {
                            drop(current.take());
                        } else {
                            let vault = current.as_ref().unwrap();
                            let key = if additions {
                                Reference::new(CommandId::new(), NonZeroU64::MIN)
                            } else {
                                assert!(vault.clear(&first));
                                first
                            };
                            vault.insert_bytes(key, b"Write a file").unwrap();
                        }
                    }
                    Ok(())
                })
                .on_refusal(|| panic!("a registration change is not a worker refusal")))
            }
        })
        .into();
        let outcome = run(&fixture, Cancellation::new()).await;
        assert_eq!(gate.active.load(Ordering::SeqCst), 0);
        let requests = server.finish().await;
        if additions {
            assert_eq!(outcome, TurnOutcome::Completed);
            assert_eq!(gate.preparations.load(Ordering::SeqCst), 2);
            assert_eq!(requests.len(), 1);
            let messages = requests[0]["messages"].to_string();
            assert!(messages.contains("<redacted>, read it, and report."));
            assert!(!messages.contains("Write a file"));
        } else {
            assert!(matches!(outcome, TurnOutcome::Blocked { reason }
                if reason.contains("Private entry ended before dispatch")));
            assert_eq!(gate.preparations.load(Ordering::SeqCst), 1);
            assert!(requests.is_empty());
        }
    }
}

#[tokio::test]
async fn automatic_compaction_corrects_a_tool_request_without_executing_it() {
    let call = Reply {
        bytes: [
            tool_preamble(),
            delta(json!({"tool_calls":[{"index":0,"id":"summary_write","type":"function","function":{"name":"write","arguments":json!({"path":"ignored.txt","content":"rejected-payload"}).to_string()}}]}), json!("tool_calls")),
            b"data: [DONE]\n\n".to_vec(),
        ].concat(),
        hold_open:false,
        status:200,
    };
    let server = FakeServer::start(vec![
        capacity_error(),
        call,
        answer("Prior work summarized."),
        answer("Continued after compaction."),
    ])
    .await;
    let fixture = Fixture::new(server.endpoint.clone());
    assert_eq!(
        run(&fixture, Cancellation::new()).await,
        TurnOutcome::Completed
    );
    assert!(fixture.tools().is_empty());
    assert!(attempts(&fixture).is_empty());
    assert_eq!(checkpoints(&fixture), 1);
    let requests = server.finish().await;
    assert_eq!(requests.len(), 4);
    assert!(requests[2]["messages"].to_string().contains("No tools ran"));
    assert!(!requests[2].to_string().contains("rejected-payload"));
    assert!(
        requests[3]["messages"]
            .to_string()
            .contains("Prior work summarized.")
    );
}
