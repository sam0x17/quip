//! Large system prompts under the measured system cost: a backend that
//! counts tokens counts the prompt once, and compaction plans with that
//! count; a prompt that leaves no room for a summary blocks before any
//! request and says so.

use super::*;
use quip_agent::{
    compaction::{
        ContextCosts, ContextOverrides, FixedContextCosts, MEASURED_SYSTEM_TOKENS,
        SYSTEM_COUNT_USER_MESSAGE,
    },
    executor::{
        AUTO_COMPACTION_OFF_REASON, PoolAdmission, SystemCount, measure_system_costs_with_pool,
    },
};
use std::collections::VecDeque;

const KIB: usize = 1024;

/// Every journal record stays below 1 MiB, so a prompt is seeded as
/// sections of at most this size, each in its own patch.
const SECTION_BYTES: usize = 256 * KIB;

/// Appends `bytes` of project rules to the chat's system prompt.
fn seed_prompt(fixture: &Fixture, bytes: usize) {
    let rule = "Keep this project rule. ";
    let text = rule.repeat(bytes / rule.len() + 1);
    for (index, part) in text.as_bytes()[..bytes].chunks(SECTION_BYTES).enumerate() {
        fixture.append(NodePayload::SystemPatch(SystemPatch {
            sections: vec![(
                format!("project_rules_{index}"),
                Some(String::from_utf8(part.to_vec()).unwrap().into()),
            )],
            ..SystemPatch::default()
        }));
    }
}

/// Starts the chat's next turn with a user message after its last run ended.
fn next_turn(fixture: &mut Fixture, text: &str) {
    let mut store = fixture.journal.store.lock().unwrap();
    let (session_id, branch_id) = (fixture.run.session_id, fixture.run.branch_id);
    let revision = store.get_branch(branch_id).unwrap().context_revision;
    store
        .execute(
            &CommandRequest::new(Command::AppendNode {
                session_id,
                branch_id,
                expected_revision: revision,
                id: NodeId::new(),
                payload: NodePayload::Message(Message::text(Role::User, text)),
                lease: None,
                consume_mail: None,
            }),
            1_000,
        )
        .unwrap();
    let CommandResult::Run(run) = store
        .execute(
            &CommandRequest::new(Command::BeginRun {
                id: RunId::new(),
                session_id,
                branch_id,
            }),
            1_000,
        )
        .unwrap()
        .result
    else {
        panic!("begin run did not return its lease");
    };
    fixture.run = run;
}

async fn run(fixture: &Fixture) -> TurnOutcome {
    tokio::time::timeout(
        Duration::from_secs(30),
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new()),
    )
    .await
    .unwrap()
    .unwrap()
}

/// The fixed costs of the chat's system prompt and tools as estimated from
/// their bytes.
fn estimated_fixed(fixture: &Fixture) -> FixedContextCosts {
    let projection = project_native(&fixture.history()).unwrap();
    FixedContextCosts::from_system(&projection.system, 0, 0)
}

fn checkpoints(fixture: &Fixture) -> usize {
    fixture
        .history()
        .iter()
        .filter(|node| matches!(node.payload, NodePayload::Compaction { .. }))
        .count()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sent {
    /// A count of the system prompt and tools beside the one user message
    /// Quip counts them with.
    SystemCount(u64),
    /// A count of the system prompt the tokenizer refused.
    Refused,
    /// A count of a whole request.
    Count,
    Summary,
    Generation,
}

/// A backend whose tokenizer counts a quarter token per request byte, in a
/// `window`-token context. Each count of a whole request adds the next of
/// `extra` tokens, so a test can make history outgrow the window. With
/// `refuse`, it refuses every count of the system prompt and tools.
struct MeasuringServer {
    endpoint: EndpointConfig,
    sent: Arc<Mutex<Vec<Sent>>>,
    task: JoinHandle<()>,
}

impl MeasuringServer {
    async fn start(window: u64, extra: Vec<u64>) -> Self {
        Self::refusing(window, extra, false).await
    }

    async fn refusing(window: u64, extra: Vec<u64>, refuse: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let endpoint = EndpointConfig::new(&format!("http://{address}/v1/chat/completions"))
            .unwrap()
            .with_tokenizer_endpoint(&format!("http://{address}/tokenize"))
            .unwrap();
        let sent = Arc::new(Mutex::new(Vec::new()));
        let recorded = sent.clone();
        let mut extra = VecDeque::from(extra);
        let task = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (mut stream, request) = read_request(stream).await;
                let mut status = "200 OK";
                let (kind, content_type, bytes) = if request.get("add_generation_prompt").is_some()
                {
                    let messages = request["messages"].as_array().unwrap();
                    let fixed = messages.len() == 2
                        && messages[0]["role"] == "system"
                        && messages[1]["role"] == "user"
                        && messages[1]["content"][0]["text"] == SYSTEM_COUNT_USER_MESSAGE;
                    let mut count = request.to_string().len() as u64 / 4;
                    if !fixed {
                        count += extra.pop_front().unwrap_or(0);
                    }
                    let ids = "1,".repeat(count as usize - 1);
                    let body = format!(
                        r#"{{"count":{count},"tokens":[{ids}1],"max_model_len":{window}}}"#
                    );
                    if fixed && refuse {
                        status = "400 Bad Request";
                        let body = r#"{"error":{"message":"No user query found in messages."}}"#;
                        (Sent::Refused, "application/json", body.as_bytes().to_vec())
                    } else if fixed {
                        (
                            Sent::SystemCount(count),
                            "application/json",
                            body.into_bytes(),
                        )
                    } else {
                        (Sent::Count, "application/json", body.into_bytes())
                    }
                } else if request.get("tools").is_none() {
                    (
                        Sent::Summary,
                        "text/event-stream",
                        answer("The user asked for a report.").bytes,
                    )
                } else {
                    (
                        Sent::Generation,
                        "text/event-stream",
                        answer("Reported.").bytes,
                    )
                };
                recorded.lock().unwrap().push(kind);
                stream.write_all(format!("HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len()).as_bytes()).await.unwrap();
                stream.write_all(&bytes).await.unwrap();
            }
        });
        Self {
            endpoint,
            sent,
            task,
        }
    }

    /// What was sent since the last call.
    fn take(&self) -> Vec<Sent> {
        std::mem::take(&mut *self.sent.lock().unwrap())
    }
}

impl Drop for MeasuringServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn system_counts(sent: &[Sent]) -> Vec<u64> {
    sent.iter()
        .filter_map(|sent| match sent {
            Sent::SystemCount(tokens) => Some(*tokens),
            _ => None,
        })
        .collect()
}

/// A 131,072-token window, which compacts at 98,304 tokens and holds about
/// 94,000 tokens of system prompt and tools beside a summary.
fn small_window() -> CompactionPolicy {
    CompactionPolicy::for_capacity(131_072, 32_768).unwrap()
}

/// On a counting backend with a 1M window, prompts of 512 KiB, 900 KiB and
/// 1 MiB, estimated above the measured threshold, are counted once, before
/// the first request, and the count serves every later turn. A turn whose
/// history outgrows the window compacts beside the counted prompt, without
/// counting it again, and answers.
#[tokio::test]
async fn a_counting_backend_counts_a_large_prompt_once_and_compacts_with_the_count() {
    for bytes in [512 * KIB, 900 * KIB, 1024 * KIB] {
        // The third turn's history is counted 900,000 tokens over its
        // prompt, past the 983,040-token trigger.
        let server = MeasuringServer::start(1_048_576, vec![0, 0, 900_000]).await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        seed_prompt(&fixture, bytes);
        let estimate = estimated_fixed(&fixture).prompt_and_tools();
        assert!(estimate > MEASURED_SYSTEM_TOKENS);

        assert_eq!(run(&fixture).await, TurnOutcome::Completed, "{bytes}");
        let sent = server.take();
        let counted = system_counts(&sent);
        assert_eq!(counted.len(), 1, "{bytes}: {sent:?}");
        assert!(counted[0] < estimate, "{bytes}: {counted:?} {estimate}");
        assert_eq!(
            sent,
            [Sent::SystemCount(counted[0]), Sent::Count, Sent::Generation],
            "{bytes}: the prompt is counted before the request is"
        );

        next_turn(&mut fixture, "Report again.");
        assert_eq!(run(&fixture).await, TurnOutcome::Completed, "{bytes}");
        assert_eq!(
            server.take(),
            [Sent::Count, Sent::Generation],
            "{bytes}: the count is cached across turns"
        );

        // A 1 MiB prompt cannot be held in a compaction checkpoint until
        // system sections are stored as blobs.
        if bytes > 900 * KIB {
            continue;
        }
        next_turn(&mut fixture, "Report once more.");
        assert_eq!(run(&fixture).await, TurnOutcome::Completed, "{bytes}");
        assert_eq!(
            server.take(),
            [Sent::Count, Sent::Summary, Sent::Count, Sent::Generation],
            "{bytes}: the history is compacted beside the counted prompt"
        );
        assert_eq!(checkpoints(&fixture), 1, "{bytes}");
    }
}

/// Without counting, a 128 KiB prompt's estimate fits below a 131,072-token
/// window's trigger with room for a summary, and the turn runs. The
/// estimates of 256 KiB and 512 KiB prompts do not, so the turn blocks
/// before any request with that estimate and the window that would hold
/// it, instead of failing to compact later.
#[tokio::test]
async fn without_counting_a_prompt_estimated_past_the_trigger_blocks_with_its_size() {
    for (bytes, fits, window) in [
        (128 * KIB, true, 0),
        (256 * KIB, false, 262_144),
        (512 * KIB, false, 524_288),
    ] {
        let server = FakeServer::start(if fits {
            vec![answer("Reported.")]
        } else {
            Vec::new()
        })
        .await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        fixture.executor.policy = small_window();
        seed_prompt(&fixture, bytes);
        let fixed = estimated_fixed(&fixture);
        let outcome = run(&fixture).await;
        let requests = server.finish().await;
        if fits {
            assert_eq!(outcome, TurnOutcome::Completed);
            assert_eq!(requests.len(), 1);
            continue;
        }
        let TurnOutcome::Blocked { reason } = outcome else {
            panic!("{bytes}: expected a block, got {outcome:?}");
        };
        let shortfall = small_window()
            .ceiling_shortfall(small_window(), fixed)
            .unwrap();
        assert!(
            shortfall.starts_with(&format!(
                "the 131072-token context cannot hold the system prompt and tool schemas \
                 (about {} tokens) and a summary below its 98304-token compaction trigger",
                fixed.total()
            )) && shortfall.contains(&format!(
                "raise the context to {window} tokens or more with a capacity measurement or a \
                 context_tokens setting"
            )),
            "{shortfall}"
        );
        assert!(reason.starts_with(&shortfall), "{reason}");
        assert!(reason.ends_with("Quip counts them exactly"), "{reason}");
        assert!(requests.is_empty(), "{bytes}: nothing is sent");
        assert_eq!(checkpoints(&fixture), 0);
    }
}

/// On the 32,768-token llama.cpp default even the count of a 1 MiB prompt
/// leaves no room for a summary, and the turn says so with the count,
/// before the request is counted or sent.
#[tokio::test]
async fn a_counted_prompt_past_a_small_windows_trigger_blocks_with_its_count() {
    let server = MeasuringServer::start(32_768, Vec::new()).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    fixture.executor.policy = CompactionPolicy::for_capacity(32_768, 32_768).unwrap();
    seed_prompt(&fixture, 1024 * KIB);
    let outcome = run(&fixture).await;
    let sent = server.take();
    let counted = system_counts(&sent);
    assert_eq!(sent, [Sent::SystemCount(counted[0])]);
    let mut costs = ContextCosts::from(estimated_fixed(&fixture));
    costs.count_system(counted[0]);
    let policy = fixture.executor.policy;
    let reason = policy.ceiling_shortfall(policy, costs.fixed).unwrap();
    assert!(
        reason.starts_with(&format!(
            "the 32768-token context cannot hold the system prompt and tool schemas (about {} \
             tokens) and a summary below its 24576-token compaction trigger",
            counted[0]
        )),
        "{reason}"
    );
    // Counted costs need no tokenizer advice.
    assert_eq!(outcome, TurnOutcome::Blocked { reason });
    assert_eq!(checkpoints(&fixture), 0);
}

/// With automatic compaction off, an overflow normally says to compact; a
/// prompt no compaction could make room beside is refused before any
/// request with its size instead.
#[tokio::test]
async fn with_auto_compaction_off_a_prompt_compaction_cannot_fit_names_its_size() {
    let server = FakeServer::start(Vec::new()).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    fixture.executor.policy = CompactionPolicy::for_capacity_with(
        131_072,
        32_768,
        ContextOverrides {
            automatic: false,
            ..ContextOverrides::default()
        },
    )
    .unwrap();
    seed_prompt(&fixture, 256 * KIB);
    let outcome = run(&fixture).await;
    assert!(server.finish().await.is_empty());
    let TurnOutcome::Blocked { reason } = outcome else {
        panic!("expected a block, got {outcome:?}");
    };
    assert_ne!(reason, AUTO_COMPACTION_OFF_REASON);
    assert!(
        reason.contains(" tokens) and a summary below its 98304-token compaction trigger"),
        "{reason}"
    );
}

/// A prompt below the threshold keeps its estimate: the request sequence
/// of a counting backend is the same as before the measured cost.
#[tokio::test]
async fn a_prompt_below_the_threshold_is_not_counted_on_its_own() {
    let server = MeasuringServer::start(1_048_576, Vec::new()).await;
    let fixture = Fixture::new(server.endpoint.clone());
    seed_prompt(&fixture, 16 * KIB);
    assert!(estimated_fixed(&fixture).prompt_and_tools() <= MEASURED_SYSTEM_TOKENS);
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    assert_eq!(server.take(), [Sent::Count, Sent::Generation]);
    assert!(fixture.executor.system_tokens.revision() == 0);
}

/// A count the tokenizer refuses, as a chat template might, is not sent
/// again with every request: the requests that follow charge the estimate
/// until the retry interval passes.
#[tokio::test]
async fn a_refused_count_is_not_sent_again_with_the_next_request() {
    let server = MeasuringServer::refusing(1_048_576, Vec::new(), true).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    seed_prompt(&fixture, 512 * KIB);
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    assert_eq!(
        server.take(),
        [Sent::Refused, Sent::Count, Sent::Generation]
    );
    next_turn(&mut fixture, "Report again.");
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    assert_eq!(server.take(), [Sent::Count, Sent::Generation]);
    assert_eq!(fixture.executor.system_tokens.revision(), 0);
}

#[derive(Default)]
struct RetiringCount {
    active: AtomicBool,
    refused: AtomicBool,
    started: AtomicUsize,
    admissions: AtomicUsize,
}

impl PoolAdmission for RetiringCount {
    fn prepare(&self, _: SessionId, _: bool) {}

    fn begin_count(&self) {
        assert!(!self.active.swap(true, Ordering::SeqCst));
        self.started.fetch_add(1, Ordering::SeqCst);
    }

    fn end_count(&self, error: Option<&mut quip_models::ModelError>) {
        assert!(self.active.swap(false, Ordering::SeqCst));
        if let Some(error) = error {
            assert_eq!(error.kind, quip_models::ErrorKind::Cancelled);
            assert!(!self.refused.swap(true, Ordering::SeqCst));
        }
    }

    fn begin(&self, _: u64, _: u64) -> Result<(), quip_models::ModelError> {
        assert!(!self.active.load(Ordering::SeqCst));
        assert!(!self.refused.load(Ordering::SeqCst));
        Ok(())
    }

    fn end(&self, _: Option<&mut quip_models::ModelError>) {}
}

impl InferenceGate for RetiringCount {
    fn acquire(&self) -> Result<Box<dyn Send>, String> {
        self.admissions.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(()))
    }

    fn pool(&self) -> Option<&dyn PoolAdmission> {
        Some(self)
    }

    fn reassign_refused(&self) -> Option<Box<dyn Send>> {
        self.refused
            .swap(false, Ordering::SeqCst)
            .then(|| Box::new(()) as Box<dyn Send>)
    }
}

fn retiring_count(server: &MeasuringServer) -> (Fixture, Arc<RetiringCount>) {
    let mut fixture = Fixture::new(server.endpoint.clone());
    let gate = Arc::new(RetiringCount::default());
    let retire = AtomicBool::new(true);
    let ModelProvider::OpenAiChat(provider) = fixture.executor.provider.clone() else {
        unreachable!()
    };
    fixture.executor.provider = provider
        .with_llama_dispatch_guard(
            move || {
                if retire.swap(false, Ordering::SeqCst) {
                    return Err(quip_models::ModelError::new(
                        quip_models::ErrorKind::Cancelled,
                        "tokenizer grant expired",
                    ));
                }
                Ok(())
            },
            std::future::pending,
        )
        .into();
    fixture.executor.inference_gate = Some(gate.clone());
    fixture.executor.policy = small_window();
    seed_prompt(&fixture, 256 * KIB);
    (fixture, gate)
}

#[tokio::test]
async fn retired_system_count_reassigns_before_an_estimated_shortfall() {
    let server = MeasuringServer::start(131_072, Vec::new()).await;
    let (fixture, gate) = retiring_count(&server);
    let policy = fixture.executor.policy;
    assert!(
        policy
            .ceiling_shortfall(policy, estimated_fixed(&fixture))
            .is_some()
    );
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    assert_eq!(gate.admissions.load(Ordering::SeqCst), 2);
    assert_eq!(gate.started.load(Ordering::SeqCst), 3);
    assert!(!gate.active.load(Ordering::SeqCst));
    assert!(gate.reassign_refused().is_none());
    assert!(matches!(
        server.take().as_slice(),
        [Sent::SystemCount(_), Sent::Count, Sent::Generation]
    ));
}

#[tokio::test]
async fn manual_system_count_returns_the_refusal_before_planning() {
    let server = MeasuringServer::start(131_072, Vec::new()).await;
    let (fixture, gate) = retiring_count(&server);
    let projection = project_native(&fixture.history()).unwrap();
    let mut costs = ContextCosts::from(estimated_fixed(&fixture));
    let count = SystemCount {
        cache: &fixture.executor.system_tokens,
        provider: &fixture.executor.provider,
        model: fixture.executor.provider.model(),
        options: &fixture.executor.request_options,
        blobs: &fixture.executor.blobs,
    };
    assert!(matches!(
        measure_system_costs_with_pool(&mut costs, &projection.system, count, gate.pool()).await,
        Err(quip_agent::compaction::CompactionError::Cancelled)
    ));
    assert!(gate.reassign_refused().is_some());
    assert!(gate.reassign_refused().is_none());
    assert!(server.take().is_empty());
    assert!(!costs.system_counted);
    for _ in 0..2 {
        measure_system_costs_with_pool(&mut costs, &projection.system, count, gate.pool())
            .await
            .unwrap();
        assert!(costs.system_counted);
    }
    assert_eq!(gate.started.load(Ordering::SeqCst), 2);
    assert!(matches!(server.take().as_slice(), [Sent::SystemCount(_)]));
}
