//! The executor under the user's `[context]` overrides: automatic compaction
//! off, configured budgets kept when the backend reports a smaller window,
//! and a configured reserve giving way to a system prompt it crowds out.

use super::*;
use quip_agent::{
    compaction::{ContextOverrides, SYSTEM_COUNT_USER_MESSAGE},
    executor::AUTO_COMPACTION_OFF_REASON,
};

fn auto_compaction_off(fixture: &mut Fixture) {
    fixture.executor.policy = CompactionPolicy::for_capacity_with(
        1_048_576,
        32_768,
        ContextOverrides {
            automatic: false,
            ..ContextOverrides::default()
        },
    )
    .unwrap();
}

fn checkpoints(fixture: &Fixture) -> usize {
    fixture
        .history()
        .iter()
        .filter(|node| matches!(node.payload, NodePayload::Compaction { .. }))
        .count()
}

async fn run(fixture: &Fixture) -> TurnOutcome {
    tokio::time::timeout(
        Duration::from_secs(10),
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new()),
    )
    .await
    .unwrap()
    .unwrap()
}

fn blocked_without_compaction(fixture: &Fixture, outcome: TurnOutcome) {
    assert_eq!(
        outcome,
        TurnOutcome::Blocked {
            reason: AUTO_COMPACTION_OFF_REASON.into()
        }
    );
    let run = fixture.saved_run();
    assert_eq!(run.state, RunState::Blocked);
    assert_eq!(run.reason.as_deref(), Some(AUTO_COMPACTION_OFF_REASON));
    assert_eq!(checkpoints(fixture), 0, "nothing may compact on its own");
}

#[tokio::test]
async fn with_auto_compaction_off_a_request_over_the_trigger_is_sent_uncompacted() {
    // A 64K chat ceiling compacts above 49,152 tokens. About 52,600
    // estimated tokens are above that and, with the 8,192-token output
    // reserve, still inside the window; about 63,400 are not.
    for (padding, fits) in [(2_700, true), (3_300, false)] {
        let server = FakeServer::start(if fits {
            vec![answer("Sent without compaction.")]
        } else {
            Vec::new()
        })
        .await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        auto_compaction_off(&mut fixture);
        fixture.append(NodePayload::Message(Message::text(
            Role::Assistant,
            "ceiling-padding|".repeat(padding),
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
        let outcome = run(&fixture).await;
        let requests = server.finish().await;
        if fits {
            assert_eq!(outcome, TurnOutcome::Completed);
            assert_eq!(checkpoints(&fixture), 0);
            assert_eq!(requests.len(), 1, "no summary request");
            assert!(requests[0].get("tools").is_some(), "the turn's own request");
            assert!(
                requests[0]["messages"]
                    .to_string()
                    .contains(&"ceiling-padding|".repeat(padding))
            );
        } else {
            blocked_without_compaction(&fixture, outcome);
            assert!(requests.is_empty(), "no model request is sent");
        }
    }
}

#[tokio::test]
async fn with_auto_compaction_off_a_counted_capacity_error_blocks() {
    let server = FakeServer::start(vec![capacity_error()]).await;
    let endpoint = server
        .endpoint
        .clone()
        .with_tokenizer_endpoint(&format!("http://{}/tokenize", server.address))
        .unwrap();
    let mut fixture = Fixture::new(endpoint);
    auto_compaction_off(&mut fixture);
    let outcome = run(&fixture).await;
    blocked_without_compaction(&fixture, outcome);
    let requests = server.finish().await;
    assert_eq!(requests.len(), 1, "only the count is sent");
    assert!(requests[0].get("add_generation_prompt").is_some());
}

fn screenshot(fixture: &Fixture, text: &str, seeds: std::ops::Range<u8>) -> NodePayload {
    let mut message = Message::text(Role::User, text);
    for seed in seeds {
        let source = fixture
            .executor
            .blobs
            .put(&[0x89, b'P', b'N', b'G', seed][..], "image/png", 1_024)
            .unwrap();
        message.content.push(ContentBlock::Image { source });
    }
    NodePayload::Message(message)
}

#[tokio::test]
async fn with_auto_compaction_off_a_request_limit_compaction_clears_blocks() {
    // Two images in a request that allows one. Automatic compaction
    // summarizes the earlier one and keeps the newest message with its
    // image; with it off the run blocks and says to compact.
    for automatic in [true, false] {
        let server = FakeServer::start(if automatic {
            vec![answer("The user sent a screenshot."), answer("Compared.")]
        } else {
            Vec::new()
        })
        .await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        if !automatic {
            auto_compaction_off(&mut fixture);
        }
        fixture.append(NodePayload::Message(Message::text(
            Role::Assistant,
            "Send the first screenshot.",
        )));
        fixture.append(screenshot(&fixture, "Here is the first one.", 0..1));
        fixture.append(NodePayload::Message(Message::text(
            Role::Assistant,
            "Send the second one.",
        )));
        fixture.append(screenshot(&fixture, "Compare it with this one.", 1..2));
        fixture.executor.request_options.max_images = 1;
        let outcome = run(&fixture).await;
        let requests = server.finish().await;
        if automatic {
            assert_eq!(outcome, TurnOutcome::Completed);
            assert_eq!(checkpoints(&fixture), 1);
            assert_eq!(requests.len(), 2, "a summary and the request");
            let images = requests[1]["messages"]
                .to_string()
                .matches("\"type\":\"image_url\"")
                .count();
            assert_eq!(images, 1, "the newest image reaches the model");
        } else {
            blocked_without_compaction(&fixture, outcome);
            assert!(requests.is_empty(), "no model request is sent");
        }
    }
}

#[tokio::test]
async fn with_auto_compaction_off_a_newest_message_over_a_request_limit_blocks_with_the_limit() {
    // Both images are in the newest message, which compaction keeps.
    // Automatic compaction summarizes the rest and still blocks with the
    // limit; with it off the run blocks with the limit at once, since
    // /compact would not help either.
    let reason = "request exceeds the image byte/count limit";
    for automatic in [true, false] {
        let server = FakeServer::start(if automatic {
            vec![answer("The user asked for screenshots.")]
        } else {
            Vec::new()
        })
        .await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        if !automatic {
            auto_compaction_off(&mut fixture);
        }
        fixture.append(NodePayload::Message(Message::text(
            Role::Assistant,
            "Send the screenshots.",
        )));
        fixture.append(screenshot(&fixture, "Compare these screenshots.", 0..2));
        fixture.executor.request_options.max_images = 1;
        assert_eq!(
            run(&fixture).await,
            TurnOutcome::Blocked {
                reason: reason.into()
            }
        );
        let run = fixture.saved_run();
        assert_eq!(run.state, RunState::Blocked);
        assert_eq!(run.reason.as_deref(), Some(reason));
        let requests = server.finish().await;
        if automatic {
            assert_eq!((checkpoints(&fixture), requests.len()), (1, 1));
        } else {
            assert_eq!(checkpoints(&fixture), 0, "nothing may compact on its own");
            assert!(requests.is_empty(), "no model request is sent");
        }
    }
}

#[tokio::test]
async fn with_auto_compaction_off_a_generation_capacity_error_blocks() {
    let server = FakeServer::start(vec![capacity_error()]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    auto_compaction_off(&mut fixture);
    let outcome = run(&fixture).await;
    blocked_without_compaction(&fixture, outcome);
    assert_eq!(server.finish().await.len(), 1, "no summary request");
}

/// Counts the system prompt and tools as `fixed` tokens and every other
/// request as `count` tokens in a `window`-token backend, answers summary
/// requests with a summary and the rest with an answer.
struct CountingServer {
    endpoint: EndpointConfig,
    requests: Arc<Mutex<Vec<Value>>>,
    task: JoinHandle<()>,
}

impl CountingServer {
    async fn start(fixed: u64, count: u64, window: u64) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let endpoint = EndpointConfig::new(&format!("http://{address}/v1/chat/completions"))
            .unwrap()
            .with_tokenizer_endpoint(&format!("http://{address}/tokenize"))
            .unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let task = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (mut stream, request) = read_request(stream).await;
                let (content_type, bytes) = if request.get("add_generation_prompt").is_some() {
                    let messages = request["messages"].as_array().unwrap();
                    let count = if is_fixed_count(messages) {
                        fixed
                    } else {
                        count
                    };
                    let body = json!({
                        "count": count,
                        "tokens": vec![1; count as usize],
                        "max_model_len": window,
                    });
                    ("application/json", body.to_string().into_bytes())
                } else if request.get("tools").is_none() {
                    (
                        "text/event-stream",
                        answer("Earlier turns were summarized.").bytes,
                    )
                } else {
                    (
                        "text/event-stream",
                        answer("Answered in the small window.").bytes,
                    )
                };
                recorded.lock().unwrap().push(request);
                stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len()).as_bytes()).await.unwrap();
                stream.write_all(&bytes).await.unwrap();
            }
        });
        Self {
            endpoint,
            requests,
            task,
        }
    }

    fn finish(self) -> Vec<Value> {
        self.task.abort();
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

/// Whether counted `messages` are the system prompt beside the one user
/// message Quip counts it with.
fn is_fixed_count(messages: &[Value]) -> bool {
    messages.len() == 2
        && messages[0]["role"] == "system"
        && messages[1]["content"][0]["text"] == SYSTEM_COUNT_USER_MESSAGE
}

#[tokio::test]
async fn a_configured_reserve_survives_the_backend_window_from_the_tokenizer() {
    // The configured profile is 1M tokens, but the backend reports 8,192.
    // There the automatic reserve is 2,048 tokens, so 7,000 counted tokens
    // are above the 6,144-token trigger; a configured 1,024-token reserve
    // moves the trigger to 7,168, and the request is sent as it is. The
    // compaction counts the 1,000-token system prompt and tools first.
    for reserve in [None, Some(1_024)] {
        let server = CountingServer::start(1_000, 7_000, 8_192).await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        fixture.executor.policy = CompactionPolicy::for_capacity_with(
            1_048_576,
            32_768,
            ContextOverrides {
                reserve,
                ..ContextOverrides::default()
            },
        )
        .unwrap();
        fixture.append(NodePayload::Message(Message::text(
            Role::Assistant,
            "An earlier answer.",
        )));
        fixture.append(NodePayload::Message(Message::text(Role::User, "Continue.")));
        assert_eq!(run(&fixture).await, TurnOutcome::Completed);
        let requests = server.finish();
        let summaries = requests
            .iter()
            .filter(|request| {
                request.get("add_generation_prompt").is_none() && request.get("tools").is_none()
            })
            .count();
        let generation = requests.last().unwrap();
        assert_eq!(generation["max_tokens"], 1_024, "the backend's window");
        let fixed = requests
            .iter()
            .filter(|request| {
                request.get("add_generation_prompt").is_some()
                    && is_fixed_count(request["messages"].as_array().unwrap())
            })
            .count();
        if reserve.is_some() {
            assert_eq!((summaries, checkpoints(&fixture)), (0, 0));
            assert_eq!(requests.len(), 2, "one count and the request");
        } else {
            assert_eq!((summaries, checkpoints(&fixture)), (1, 1));
            assert_eq!(fixed, 1, "the compaction counts the fixed prompt once");
        }
    }
}

/// About 405,000 estimated tokens of custom prompt, since each digit is
/// charged a token: more than the trigger a configured 131,072-token
/// reserve leaves at a 524,288-token window (393,216), less than the
/// automatic 65,536-token reserve leaves (458,752).
fn large_custom_prompt(fixture: &mut Fixture) {
    fixture.executor.custom_system_prompt = "0123456789".repeat(40_500).into();
}

fn configured_reserve(fixture: &mut Fixture, window: u64, reserve: u64) {
    fixture.executor.policy = CompactionPolicy::for_capacity_with(
        window,
        32_768,
        ContextOverrides {
            reserve: Some(reserve),
            ..ContextOverrides::default()
        },
    )
    .unwrap();
}

#[tokio::test]
async fn a_configured_reserve_gives_way_to_a_system_prompt_it_crowds_out() {
    let server = FakeServer::start(vec![answer("Answered under the large prompt.")]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    configured_reserve(&mut fixture, 524_288, 131_072);
    large_custom_prompt(&mut fixture);
    // Under the configured trigger no summary could fit beside the prompt,
    // so the request uses the automatic reserve and is sent as it is.
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    let requests = server.finish().await;
    assert_eq!(requests.len(), 1, "no summary request");
    assert!(requests[0].get("tools").is_some(), "the turn's own request");
    assert_eq!(requests[0]["max_tokens"], 32_768);
    assert_eq!(checkpoints(&fixture), 0);
}

#[tokio::test]
async fn a_configured_reserve_gives_way_to_a_system_prompt_in_the_backend_window() {
    // A configured 262,144-token reserve holds the prompt below the 1M
    // profile's 786,432-token trigger. The tokenizer reports a 524,288-token
    // backend, where that reserve is clamped to 131,072 tokens and its
    // trigger falls below the prompt: the request uses the automatic reserve
    // there, and 420,000 counted tokens are sent without compaction.
    let server = CountingServer::start(420_000, 420_000, 524_288).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    configured_reserve(&mut fixture, 1_048_576, 262_144);
    large_custom_prompt(&mut fixture);
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    let requests = server.finish();
    assert_eq!(
        requests.len(),
        3,
        "a count of the prompt, a count of the request and the request"
    );
    assert!(is_fixed_count(requests[0]["messages"].as_array().unwrap()));
    assert!(requests[1].get("add_generation_prompt").is_some());
    assert!(requests[2].get("tools").is_some(), "the turn's own request");
    assert_eq!(requests[2]["max_tokens"], 32_768);
    assert_eq!(checkpoints(&fixture), 0);
}

#[tokio::test]
async fn a_configured_reserve_gives_way_to_the_count_a_compaction_takes() {
    // A configured 131,072-token reserve moves a 524,288-token window's
    // trigger to 393,216. The estimated prompt fits below it, so the turn
    // sends its request uncounted, and the request's count of 400,000 starts
    // a compaction. The compaction counts the prompt and tools at 392,000,
    // which leave no room for a summary below the configured trigger but do
    // below the automatic reserve's 458,752, so it compacts under that one.
    let server = CountingServer::start(392_000, 400_000, 524_288).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    configured_reserve(&mut fixture, 524_288, 131_072);
    fixture.append(NodePayload::Message(Message::text(
        Role::Assistant,
        "older-turn-padding|".repeat(2_000),
    )));
    fixture.append(NodePayload::Message(Message::text(Role::User, "Continue.")));
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    let requests = server.finish();
    let fixed = requests
        .iter()
        .filter(|request| {
            request.get("add_generation_prompt").is_some()
                && is_fixed_count(request["messages"].as_array().unwrap())
        })
        .count();
    let summaries = requests
        .iter()
        .filter(|request| {
            request.get("add_generation_prompt").is_none() && request.get("tools").is_none()
        })
        .count();
    assert_eq!((fixed, summaries, checkpoints(&fixture)), (1, 1, 1));
    assert!(
        requests.last().unwrap().get("tools").is_some(),
        "the turn's own request"
    );
}

#[tokio::test]
async fn a_correction_survives_compaction_reopen_and_fork_in_model_requests() {
    // Deliberately omit both instructions from the generated summary.
    let server = FakeServer::start(vec![
        answer("A report is in progress."),
        answer("Drafted."),
        answer("Checked."),
        answer("Finished."),
    ])
    .await;
    let mut fixture = Fixture::with_storage(server.endpoint.clone(), true, true);
    fixture.executor.policy = CompactionPolicy::for_capacity(65_536, 4_096).unwrap();
    let original = "Use Python for the chart.";
    let correction = "Correction, use only Rust for the chart.";
    let tail = "Keep the chart in the report.";
    let followup = "Check the chart labels.";
    let fork_input = "Finish the report here.";
    // The older answer alone exceeds the 49,152-token trigger and separates
    // the correction from the recent tail. It fits in one summary request.
    for (role, text) in [
        (Role::User, original.into()),
        (Role::Assistant, "Understood.".into()),
        (Role::User, correction.into()),
        (Role::Assistant, "obsolete trace|".repeat(3_000)),
        (Role::User, tail.into()),
    ] {
        fixture.append(NodePayload::Message(Message::text(role, text)));
    }
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    assert_eq!(checkpoints(&fixture), 1);

    let database = fixture.root.path().join("sessions.sqlite3");
    *fixture.journal.store.lock().unwrap() = Store::open(database).unwrap();
    skill_execution::begin_followup(&mut fixture, followup);
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);

    fixture.run = {
        let mut store = fixture.journal.store.lock().unwrap();
        let source = store.get_session(fixture.run.session_id).unwrap();
        let branch = store.get_branch(fixture.run.branch_id).unwrap();
        let session_id = SessionId::new();
        let branch_id = BranchId::new();
        store
            .execute(
                &CommandRequest::new(Command::ForkSession {
                    source_session_id: source.id,
                    expected_revision: source.metadata_revision,
                    expected_context_revision: branch.context_revision,
                    target: SessionForkTarget::ActiveLeaf,
                    id: session_id,
                    branch_id,
                    cwd: None,
                    environment: None,
                }),
                1_002,
            )
            .unwrap();
        let fork = store.get_branch(branch_id).unwrap();
        let result = store
            .execute(
                &CommandRequest::new(Command::BeginTurn {
                    id: RunId::new(),
                    session_id,
                    branch_id,
                    expected_revision: fork.context_revision,
                    user_node_id: NodeId::new(),
                    message: Message::text(Role::User, fork_input),
                    from_queue: None,
                    supersede: None,
                }),
                1_003,
            )
            .unwrap();
        let CommandResult::Run(run) = result.result else {
            panic!("fork must have its own run");
        };
        run
    };
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);

    let requests = server.finish().await;
    assert_eq!(requests.len(), 4);
    assert!(requests[0].get("tools").is_none());
    assert!(requests[0]["messages"].to_string().contains(correction));
    for (request, latest) in requests[1..].iter().zip([tail, followup, fork_input]) {
        assert!(request.get("tools").is_some());
        let messages = request["messages"].as_array().unwrap();
        assert_eq!(messages.last().unwrap()["content"][0]["text"], latest);
        let wire = request["messages"].to_string();
        assert!(!wire.contains("obsolete trace|"));
        for text in [original, correction, tail, "A report is in progress."] {
            assert_eq!(wire.matches(text).count(), 1, "{text}");
        }
        assert!(wire.find(original) < wire.find(correction));
        assert!(wire.find(correction) < wire.find(tail));
    }
}
